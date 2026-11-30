//! One user command coordinates backup availability and the database lifecycle.
use super::*;
use sandbox_core::Project;
use sandbox_sandboxes::sandbox::Action;

impl Runtime {
    pub fn run_sandbox(self: &Arc<Self>, project: &Project, replace_databases: bool) -> Result<()> {
        anyhow::ensure!(!self.is_stopping(), "Application is shutting down");
        let manager = self
            .manager_for(&project.id)
            .with_context(|| format!("Unknown project {}", project.id))?;
        let runtime = self.clone();
        let progress = manager.clone();
        let project = project.clone();
        manager.launch_prepared(
            if replace_databases {
                Action::Create
            } else {
                Action::Run
            },
            move |controller| {
                controller.reconcile()?;
                let cancel = controller.cancellation();
                anyhow::ensure!(!cancel.load(Ordering::Acquire), "Cancelled");
                // A normal start never refreshes an existing generation, even if S3 has
                // newer data. A replacing one takes the pair the project has, imported or
                // downloaded, and downloads only when there is none.
                if replace_databases || !controller.has_database_data()? {
                    let backups = runtime.backups();
                    backups.ensure_latest(&project, &cancel, move |stage, fraction| {
                        progress.report(stage, fraction)
                    })?;
                }
                anyhow::ensure!(!cancel.load(Ordering::Acquire), "Cancelled");
                Ok(())
            },
        )
    }
}
