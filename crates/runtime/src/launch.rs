//! One user command coordinates profile validation, project backups and the sandbox lifecycle.
use super::*;
use sandbox_core::models::ComposeLaunchSpec;
use sandbox_sandboxes::sandbox::Action;

impl Runtime {
    pub fn save_launch_profile(
        &self,
        id: &SandboxId,
        spec: ComposeLaunchSpec,
        cancel: &AtomicBool,
    ) -> Result<ComposeLaunchSpec> {
        let _ = (id, spec, cancel);
        anyhow::bail!(
            "Automatic project launch profiles are inactive. Launch your project manually and attach monitoring."
        )
    }
    pub fn run_sandbox(self: &Arc<Self>, id: &SandboxId, replace_databases: bool) -> Result<()> {
        ensure!(!self.is_stopping(), "Application is shutting down");
        let manager = self.manager(id)?;
        let runtime = self.clone();
        let id = id.clone();
        let progress = manager.clone();
        manager.launch_prepared(
            if replace_databases {
                Action::Create
            } else {
                Action::Run
            },
            move |controller| {
                controller.reconcile()?;
                let cancel = controller.cancellation();
                let sandbox = runtime.catalog.sandbox(&id)?;
                ensure!(!cancel.load(Ordering::Acquire), "Cancelled");
                // A normal start never refreshes an existing generation, even if S3 has newer data.
                if replace_databases || !controller.has_database_data()? {
                    let backups = runtime.backups(&sandbox.project_id)?;
                    backups.ensure_latest(&cancel, move |stage, fraction| {
                        progress.report(stage, fraction)
                    })?;
                }
                ensure!(!cancel.load(Ordering::Acquire), "Cancelled");
                Ok(())
            },
        )
    }
}
