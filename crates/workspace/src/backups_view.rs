use crate::theme::ThemePalette as _;
use crate::{
    backup_cache::{self, Cache, Progress, SOURCES, Snapshot},
    backups::{Backup, DownloadError, format_size},
    icons::Icon,
    theme::{Palette, ThemeMode},
};
use gpui::{Context, Div, Render, Window, div, prelude::*, px, rgb};
use sandbox_backups::service::Service;
use sandbox_core::Project;
use sandbox_ui::meter::progress_value;
use sandbox_ui::selectable_text::SelectableText;
use std::sync::{Arc, atomic::Ordering};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

enum Transfer {
    Idle,
    Running {
        bytes: u64,
        speed: u64,
        started: Instant,
    },
    Verifying {
        bytes: u64,
        total: u64,
    },
    WaitingForVerification,
    VerificationFailed,
    Verified,
}
struct Row {
    expanded: bool,
    loading: bool,
    remote: Option<Backup>,
    error: Option<String>,
    transfer: Transfer,
}
enum Event {
    /// Checks carry the epoch they were started in; a project switch retires
    /// every check still in flight.
    Local(u64, Result<Snapshot, String>),
    Listed(u64, usize, Result<Option<Backup>, String>),
    Progress(Progress),
    Finished(Result<Snapshot, DownloadError>),
    ImportFinished(Result<Snapshot, DownloadError>),
    IntegrityFinished(Result<Snapshot, DownloadError>),
}
pub struct BackupsView {
    service: Arc<Service>,
    revision: u64,
    epoch: u64,
    project: Project,
    rows: [Row; 2],
    events: mpsc::Sender<Event>,
    theme: ThemeMode,
    cache: Option<Cache>,
    local: Snapshot,
    local_loading: bool,
    local_error: Option<String>,
    cancel: Option<backup_cache::UpdateControl>,
    integrity_check: bool,
    cancelling: bool,
    publishing: bool,
    import_sizes: Option<[u64; 2]>,
    message: Option<String>,
}
impl BackupsView {
    pub fn new(service: Arc<Service>, theme: ThemeMode, cx: &mut Context<Self>) -> Self {
        let (events, receiver) = mpsc::channel();
        cx.spawn(async move |view, cx| {
            loop {
                gpui::Timer::after(Duration::from_millis(100)).await;
                let pending: Vec<_> = receiver.try_iter().collect();
                if view
                    .update(cx, |view, cx| {
                        let revision = view.service.revision.load(Ordering::Acquire);
                        if revision != view.revision && !view.busy() {
                            view.revision = revision;
                            view.check(cx);
                        }
                        if pending.is_empty() {
                            return;
                        }
                        for event in pending {
                            view.handle(event, cx);
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        // No project is selected yet. The first `set_project` checks its cache;
        // checking a placeholder here would race that check with a result for
        // another cache.
        Self {
            revision: service.revision.load(Ordering::Acquire),
            epoch: 0,
            service,
            theme,
            project: Project::default_project(),
            events,
            rows: std::array::from_fn(|_| Row {
                expanded: false,
                loading: false,
                remote: None,
                error: None,
                transfer: Transfer::Idle,
            }),
            cache: None,
            local: Snapshot::default(),
            local_loading: false,
            local_error: None,
            cancel: None,
            integrity_check: false,
            cancelling: false,
            publishing: false,
            import_sizes: None,
            message: None,
        }
    }
    pub fn busy(&self) -> bool {
        self.cancel.is_some() || self.local_loading || self.rows.iter().any(|row| row.loading)
    }
    /// A download, import or verification of this project is running. Its
    /// progress belongs to this view, so the project cannot be switched away
    /// from until it finishes; plain checks do not block switching.
    pub fn updating(&self) -> bool {
        self.cancel.is_some()
    }
    pub fn set_theme(&mut self, theme: ThemeMode, cx: &mut Context<Self>) {
        self.theme = theme;
        cx.notify();
    }
    /// Switches the view to another project's cache slot and rechecks it. Checks
    /// still running for the previous project finish harmlessly: they report
    /// under the retired epoch and are dropped.
    pub fn set_project(&mut self, project: &Project, cx: &mut Context<Self>) {
        self.epoch += 1;
        self.project = project.clone();
        self.cache = self.service.cache_for(project).ok();
        self.message = None;
        self.local_error = None;
        self.local = Snapshot::default();
        self.local_loading = false;
        self.import_sizes = None;
        for row in &mut self.rows {
            row.loading = false;
            row.remote = None;
            row.error = None;
            row.transfer = Transfer::Idle;
            row.expanded = false;
        }
        // The check started here reads the cache as it is now.
        self.revision = self.service.revision.load(Ordering::Acquire);
        if !self.updating() && self.cache.is_some() {
            self.check(cx);
        }
        cx.notify();
    }
    fn remote(&self) -> Option<[Backup; 2]> {
        Some([self.rows[0].remote.clone()?, self.rows[1].remote.clone()?])
    }
    fn current(&self) -> bool {
        self.remote().is_some_and(|remote| {
            self.project
                .storage
                .as_ref()
                .is_some_and(|config| self.local.current(config, &remote))
        })
    }
    fn actionable(&self) -> bool {
        !self.busy()
            && self.local_error.is_none()
            && self.cache.is_some()
            && self
                .rows
                .iter()
                .all(|row| row.error.is_none() && row.remote.is_some())
            && !self.current()
    }
    fn check_remote(&mut self) {
        let epoch = self.epoch;
        for index in 0..2 {
            self.rows[index].loading = true;
            self.rows[index].error = None;
            let events = self.events.clone();
            if let Err(error) = self
                .service
                .check_remote(&self.project, index, move |result| {
                    let _ = events.send(Event::Listed(epoch, index, result));
                })
            {
                self.rows[index].loading = false;
                self.rows[index].error = Some(error.to_string());
            }
        }
    }
    fn check(&mut self, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.message = None;
        self.local_loading = true;
        let events = self.events.clone();
        let epoch = self.epoch;
        if let Err(error) = self.service.check_local(&self.project, move |result| {
            let _ = events.send(Event::Local(epoch, result));
        }) {
            self.local_loading = false;
            self.local_error = Some(error.to_string());
        }
        if self.project.storage.is_some() {
            self.check_remote();
        }
        cx.notify();
    }
    fn download(&mut self, cx: &mut Context<Self>) {
        if !self.actionable() {
            return;
        }
        let Some(remote) = self.remote() else {
            return;
        };
        self.cancelling = false;
        self.publishing = false;
        self.message = None;
        for row in &mut self.rows {
            row.transfer = Transfer::Idle;
        }
        let events = self.events.clone();
        let finish = self.events.clone();
        match self.service.download(
            &self.project,
            remote,
            move |event| {
                let _ = events.send(Event::Progress(event));
            },
            move |result| {
                let _ = finish.send(Event::Finished(result));
            },
        ) {
            Ok(control) => self.cancel = Some(control),
            Err(error) => self.message = Some(error.to_string()),
        }
        cx.notify();
    }
    fn import_files(&mut self, cx: &mut Context<Self>) {
        if self.busy() || self.cache.is_none() {
            return;
        }
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Choose clickhouse.tar.zst and mysql.xbstream.zst".into()),
        });
        cx.spawn(async move |view, cx| {
            let paths = match receiver.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) => return, // The dialog was cancelled.
                Ok(Err(error)) => {
                    let _ = view.update(cx, |view, cx| {
                        view.message = Some(format!("Could not open the file dialog: {error}"));
                        cx.notify();
                    });
                    return;
                }
                Err(_) => return,
            };
            let Some(files) = classify_import(&paths) else {
                let _ = view.update(cx, |view, cx| {
                    view.message = Some(
                        "Choose exactly two archives: clickhouse.tar.zst and mysql.xbstream.zst."
                            .into(),
                    );
                    cx.notify();
                });
                return;
            };
            let _ = view.update(cx, |view, cx| view.start_import(files, cx));
        })
        .detach();
    }
    fn start_import(&mut self, files: [std::path::PathBuf; 2], cx: &mut Context<Self>) {
        self.cancelling = false;
        self.publishing = false;
        self.message = None;
        for row in &mut self.rows {
            row.transfer = Transfer::Idle;
        }
        self.import_sizes = Some(std::array::from_fn(|index| {
            std::fs::metadata(&files[index]).map_or(0, |meta| meta.len())
        }));
        let events = self.events.clone();
        let finish = self.events.clone();
        match self.service.import(
            &self.project,
            files,
            move |event| {
                let _ = events.send(Event::Progress(event));
            },
            move |result| {
                let _ = finish.send(Event::ImportFinished(result));
            },
        ) {
            Ok(control) => self.cancel = Some(control),
            Err(error) => {
                self.import_sizes = None;
                self.message = Some(error.to_string());
            }
        }
        cx.notify();
    }
    fn verify_integrity(&mut self, cx: &mut Context<Self>) {
        if self.busy() || self.local.pair.is_none() {
            return;
        }
        self.integrity_check = true;
        self.cancelling = false;
        self.publishing = false;
        self.message = None;
        for row in &mut self.rows {
            row.transfer = Transfer::Idle;
        }
        let events = self.events.clone();
        let finish = self.events.clone();
        match self.service.verify(
            &self.project,
            move |event| {
                let _ = events.send(Event::Progress(event));
            },
            move |result| {
                let _ = finish.send(Event::IntegrityFinished(result));
            },
        ) {
            Ok(control) => self.cancel = Some(control),
            Err(error) => {
                self.integrity_check = false;
                self.message = Some(error.to_string());
            }
        }
        cx.notify();
    }
    fn cancel(&mut self, cx: &mut Context<Self>) {
        if !self.publishing
            && let Some(cancel) = &self.cancel
        {
            if cancel.cancel() {
                self.cancelling = true;
            } else {
                self.publishing = true;
            }
            cx.notify();
        }
    }
    fn handle(&mut self, event: Event, _: &mut Context<Self>) {
        if matches!(
            event,
            Event::Finished(_) | Event::ImportFinished(_) | Event::IntegrityFinished(_)
        ) {
            // The operation announced its completion before this event was
            // sent. Adopt the announcement so it does not start a second check
            // that clears the result message.
            self.revision = self.service.revision.load(Ordering::Acquire);
        }
        match event {
            Event::Local(epoch, result) => {
                if epoch == self.epoch {
                    self.local_loading = false;
                    match result {
                        Ok(local) => {
                            self.local = local;
                            self.local_error = None;
                        }
                        Err(error) => self.local_error = Some(error),
                    }
                }
            }
            Event::Listed(epoch, index, result) => {
                if epoch == self.epoch {
                    let row = &mut self.rows[index];
                    row.loading = false;
                    match result {
                        Ok(remote) => row.remote = remote,
                        Err(error) => {
                            row.remote = None;
                            row.error = Some(error);
                        }
                    }
                }
            }
            Event::Progress(progress) => match progress {
                Progress::Started(index) => {
                    self.rows[index].transfer = Transfer::Running {
                        bytes: 0,
                        speed: 0,
                        started: Instant::now(),
                    };
                    tracing::info!(target:"app::download",source=SOURCES[index].0,"Backup download started");
                }
                Progress::Bytes(index, bytes) => {
                    if let Transfer::Running {
                        bytes: current,
                        speed,
                        started,
                    } = &mut self.rows[index].transfer
                    {
                        *current = bytes;
                        *speed = (bytes as f64 / started.elapsed().as_secs_f64().max(0.1)) as u64;
                    }
                }
                Progress::WaitingForVerification(index) => {
                    self.rows[index].transfer = Transfer::WaitingForVerification;
                }
                Progress::Verifying(index) => {
                    let total = if let Some(sizes) = self.import_sizes {
                        sizes[index]
                    } else if self.integrity_check {
                        self.local
                            .pair
                            .as_ref()
                            .map_or(0, |pair| pair.records[index].size)
                    } else {
                        self.rows[index]
                            .remote
                            .as_ref()
                            .map_or(0, |remote| remote.size)
                    };
                    self.rows[index].transfer = Transfer::Verifying { bytes: 0, total };
                    tracing::info!(target:"app::download",source=SOURCES[index].0,"Verifying backup archive");
                }
                Progress::VerificationBytes(index, bytes, total) => {
                    self.rows[index].transfer = Transfer::Verifying { bytes, total };
                }
                Progress::VerificationFailed(index) => {
                    self.rows[index].transfer = Transfer::VerificationFailed
                }
                Progress::Verified(index) => self.rows[index].transfer = Transfer::Verified,
                Progress::Publishing => self.publishing = true,
                Progress::WaitingForReaders => {
                    self.message =
                        Some("Waiting for restores to release the current backups…".into())
                }
            },
            Event::IntegrityFinished(result) => {
                self.cancel = None;
                self.integrity_check = false;
                self.cancelling = false;
                self.publishing = false;
                for row in &mut self.rows {
                    row.transfer = Transfer::Idle;
                }
                match result {
                    Ok(local) => {
                        let valid = !local.missing();
                        self.local = local;
                        self.local_error = None;
                        self.message = Some(
                            if valid {
                                "Both local backups passed integrity verification."
                            } else {
                                "Integrity verification failed. Download the backups again."
                            }
                            .into(),
                        );
                        if valid {
                            tracing::info!(target:"app::download", "Local backup integrity verified");
                        } else {
                            tracing::error!(target:"app::download", "Local backup integrity verification failed");
                        }
                    }
                    Err(DownloadError::Cancelled) => {
                        self.message =
                            Some("Verification cancelled. Local files are unchanged.".into());
                        tracing::info!(target:"app::download", "Local verification cancelled");
                    }
                    Err(DownloadError::Failed(error)) => {
                        self.local_error = Some(format!("Could not verify local backups: {error}"));
                        tracing::error!(target:"app::download", %error, "Could not verify local backups");
                    }
                }
            }
            Event::Finished(result) => {
                self.cancel = None;
                self.cancelling = false;
                self.publishing = false;
                self.import_sizes = None;
                for row in &mut self.rows {
                    row.transfer = Transfer::Idle;
                }
                match result {
                    Ok(local) => {
                        self.local = local;
                        self.message = Some("Both backups downloaded and verified.".into());
                        tracing::info!(target:"app::download","Verified backup pair activated");
                        self.check_remote();
                    }
                    Err(DownloadError::Cancelled) => {
                        self.message =
                            Some("Download cancelled. Current local backups are unchanged.".into());
                        tracing::info!(target:"app::download","Backup update cancelled");
                    }
                    Err(DownloadError::Failed(error)) => {
                        tracing::error!(target:"app::download",%error,"Backup update failed; previous pair retained");
                        self.message = Some(format!(
                            "Update failed: {error}. Current local backups are unchanged."
                        ));
                    }
                }
            }
            Event::ImportFinished(result) => {
                self.cancel = None;
                self.cancelling = false;
                self.publishing = false;
                self.import_sizes = None;
                for row in &mut self.rows {
                    row.transfer = Transfer::Idle;
                }
                match result {
                    Ok(local) => {
                        self.local = local;
                        self.local_error = None;
                        self.message = Some("Both archives imported and verified.".into());
                        tracing::info!(target:"app::download","Imported backup pair activated");
                    }
                    Err(DownloadError::Cancelled) => {
                        self.message =
                            Some("Import cancelled. Current local backups are unchanged.".into());
                        tracing::info!(target:"app::download","Backup import cancelled");
                    }
                    Err(DownloadError::Failed(error)) => {
                        tracing::error!(target:"app::download",%error,"Backup import failed; previous pair retained");
                        self.message = Some(format!(
                            "Import failed: {error}. Current local backups are unchanged."
                        ));
                    }
                }
            }
        }
    }
    fn row_status(&self, index: usize) -> &str {
        let row = &self.rows[index];
        let importing = self.import_sizes.is_some();
        match row.transfer {
            Transfer::Running { .. } => {
                return if importing {
                    "Copying…"
                } else {
                    "Downloading…"
                };
            }
            Transfer::WaitingForVerification => {
                return if importing {
                    "Copied · waiting for verification"
                } else {
                    "Downloaded · waiting for verification"
                };
            }
            Transfer::Verifying { .. } => return "Verifying archive…",
            Transfer::VerificationFailed => return "Verification failed",
            Transfer::Verified => {
                return if self.integrity_check {
                    "Verified"
                } else {
                    "Verified · waiting for pair"
                };
            }
            Transfer::Idle => {}
        }
        if self.local_loading {
            "Checking local copy…"
        } else if row.loading {
            "Checking S3…"
        } else if row.error.is_some() {
            "S3 unavailable · freshness unknown"
        } else if self.local_error.is_some() {
            "Local check failed"
        } else if self.local.pair.is_some() && !self.local.valid[index] {
            "Local file changed · verify or download"
        } else if !self.local.valid[index] {
            "Not downloaded"
        } else if self.local.imported() {
            "Imported from local files"
        } else if self.project.storage.is_none() {
            "S3 not configured · import local files"
        } else if row.remote.is_none() {
            "No backup in S3"
        } else if self.local.pair.as_ref().is_some_and(|pair| {
            self.project.storage.as_ref().is_some_and(|config| {
                pair.origin == backup_cache::Origin::new(config)
                    && row
                        .remote
                        .as_ref()
                        .is_some_and(|remote| pair.records[index].matches(remote))
            })
        }) {
            "Up to date"
        } else {
            "Update available"
        }
    }

    fn row(&self, index: usize, palette: Palette, cx: &Context<Self>) -> Div {
        let row = &self.rows[index];
        let local = self.local.pair.as_ref().map(|pair| &pair.records[index]);
        let local_summary = if self.local_loading {
            "Checking…".into()
        } else if self.local_error.is_some() {
            "Unavailable".into()
        } else if let Some(record) = local.filter(|_| self.local.valid[index]) {
            compact_metadata(&record.modified, record.size)
        } else if local.is_some() {
            "Invalid".into()
        } else {
            "Missing".into()
        };
        let remote_summary = if self.project.storage.is_none() {
            "Not configured".into()
        } else if row.loading {
            "Checking…".into()
        } else if row.error.is_some() {
            "Unavailable".into()
        } else if let Some(remote) = &row.remote {
            compact_metadata(&remote.modified.to_string(), remote.size)
        } else {
            "Missing".into()
        };
        let status_error = matches!(row.transfer, Transfer::VerificationFailed)
            || row.error.is_some()
            || self.local_error.is_some()
            || (!self.local_loading && local.is_some() && !self.local.valid[index]);
        let summary = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_x_3()
                    .gap_y_1()
                    .child(SOURCES[index].0)
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(if status_error {
                                palette.error
                            } else {
                                palette.text_muted
                            }))
                            .child(self.row_status(index).to_owned()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_x_4()
                    .gap_y_1()
                    .text_sm()
                    .text_color(rgb(palette.text_muted))
                    .child(div().child(format!("Local: {local_summary}")))
                    .child(div().child(format!("S3: {remote_summary}"))),
            );
        let mut content = div()
            .flex()
            .flex_col()
            .min_w_0()
            .py_2()
            .gap_2()
            .border_b_1()
            .border_color(rgb(palette.border))
            .child(
                control(
                    ("backup-details", index),
                    "",
                    palette,
                    true,
                    cx,
                    move |view, _, cx| {
                        view.rows[index].expanded = !view.rows[index].expanded;
                        cx.notify();
                    },
                )
                .w_full()
                .h_auto()
                .min_w_0()
                .px_2()
                .py_2()
                .gap_2()
                .justify_start()
                .bg(gpui::transparent_black())
                .border_color(gpui::transparent_black())
                .child(summary)
                .child(
                    Icon::ChevronDown
                        .render(palette.icon_muted)
                        .with_transformation(gpui::Transformation::rotate(gpui::radians(
                            if row.expanded {
                                0.
                            } else {
                                -std::f32::consts::FRAC_PI_2
                            },
                        ))),
                ),
            );
        if let Some(error) = &row.error {
            content = content.child(div().px_2().text_sm().text_color(rgb(palette.error)).child(
                SelectableText::new(
                    gpui::SharedString::from(format!("backup-error-{error}")),
                    error.clone(),
                    palette,
                ),
            ));
        }
        if let Some(error) = local.and_then(|record| record.verification_error.as_ref()) {
            content = content.child(div().px_2().text_sm().text_color(rgb(palette.error)).child(
                SelectableText::new(
                    "backup-verification-error",
                    format!("Local verification: {error}"),
                    palette,
                ),
            ));
        }
        if row.expanded {
            let mut details = div()
                .flex()
                .flex_col()
                .min_w_0()
                .px_2()
                .pb_1()
                .gap_1()
                .text_sm()
                .text_color(rgb(palette.text_muted))
                .child(detail(
                    palette,
                    index,
                    "Source",
                    match &self.project.storage {
                        Some(config) => format!(
                            "{}/{}/{}",
                            config.endpoint.trim_end_matches('/'),
                            config.bucket,
                            SOURCES[index].1
                        ),
                        None => "S3 not configured".into(),
                    },
                ));
            if let Some(remote) = &row.remote {
                details = details
                    .child(detail(
                        palette,
                        index,
                        "S3 file",
                        remote.file_name().to_owned(),
                    ))
                    .child(detail(
                        palette,
                        index,
                        "S3 modified",
                        exact_date(&remote.modified.to_string()),
                    ));
            }
            if let Some(record) = local {
                details = details
                    .child(detail(
                        palette,
                        index,
                        "Local source file",
                        record.key.clone(),
                    ))
                    .child(detail(
                        palette,
                        index,
                        "Local modified",
                        exact_date(&record.modified),
                    ));
                if let Some(pair) = &self.local.pair
                    && let Some(cache) = &self.cache
                    && let Ok(directory) = cache.directory(&pair.generation)
                {
                    details = details.child(detail(
                        palette,
                        index,
                        "Local path",
                        directory
                            .join(backup_cache::FILES[index])
                            .display()
                            .to_string(),
                    ));
                }
            }
            content = content.child(details);
        }
        let progress = match row.transfer {
            Transfer::Running { bytes, speed, .. } => Some((
                bytes,
                self.import_sizes
                    .map_or(0, |sizes| sizes[index])
                    .max(row.remote.as_ref().map_or(0, |backup| backup.size)),
                Some(speed),
            )),
            Transfer::Verifying { bytes, total } => Some((bytes, total, None)),
            _ => None,
        };
        if let Some((bytes, total, speed)) = progress {
            // Compressed input may be buffered ahead of decompression; verification
            // reaches 100% only after structural checks and the digest succeed.
            let fraction = if total == 0 {
                0.
            } else {
                (bytes as f64 / total as f64).clamp(0., if speed.is_some() { 1. } else { 0.99 })
            };
            content = content
                .child(
                    div()
                        .h(px(2.))
                        .w_full()
                        .bg(rgb(palette.element_background))
                        .child(
                            div()
                                .h_full()
                                .w(gpui::relative(fraction as f32))
                                .bg(rgb(palette.icon)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap_2()
                        .text_sm()
                        .text_color(rgb(palette.text_muted))
                        .child(progress_value(44., format!("{:.0}%", fraction * 100.)))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .child(progress_value(80., format_size(bytes)))
                                .child("/")
                                .child(progress_value(80., format_size(total))),
                        )
                        .children(speed.map(|speed| {
                            progress_value(104., format!("{}/s", format_size(speed)))
                        })),
                );
        }
        content
    }
}

fn control(
    id: impl Into<gpui::ElementId>,
    label: &str,
    palette: Palette,
    enabled: bool,
    cx: &Context<BackupsView>,
    action: impl Fn(&mut BackupsView, &mut Window, &mut Context<BackupsView>) + 'static,
) -> gpui::Stateful<Div> {
    let action = std::rc::Rc::new(action);
    let key_action = action.clone();
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .px_3()
        .h(px(28.0))
        .flex_shrink_0()
        .rounded_sm()
        .border_1()
        .border_color(rgb(palette.border))
        .text_sm()
        .bg(rgb(palette.element_background))
        .text_color(rgb(if enabled {
            palette.text
        } else {
            palette.text_muted
        }))
        .when(enabled, |button| {
            button
                .tab_index(0)
                .cursor_pointer()
                .hover(|button| button.bg(rgb(palette.element_hover)))
                .focus(|button| button.border_color(rgb(palette.border_focused)))
        })
        .on_click(cx.listener(move |view, _, window, cx| {
            if enabled {
                action(view, window, cx);
            }
        }))
        .on_key_down(
            cx.listener(move |view, event: &gpui::KeyDownEvent, window, cx| {
                if enabled && matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    key_action(view, window, cx);
                    cx.stop_propagation();
                }
            }),
        )
        .child(label.to_owned())
}

impl Render for BackupsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.theme.palette(window.appearance());
        let label = if self.cancel.is_some() {
            if self.publishing {
                "Finishing…"
            } else if self.cancelling {
                "Cancelling…"
            } else {
                "Cancel"
            }
        } else if self.project.storage.is_none() {
            "No S3 connection"
        } else if self.local.missing() {
            "Download"
        } else if self.current() {
            "Up to date"
        } else {
            "Update"
        };
        let enabled = if self.cancel.is_some() {
            !self.publishing && !self.cancelling
        } else {
            self.actionable()
        };
        div()
            .id("backups-content")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .p_4()
            .text_color(rgb(palette.text))
            .bg(rgb(palette.editor_background))
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .pb_2()
                    .child(div().text_lg().child("Backups"))
                    .child(div().flex_1())
                    .child(control(
                        "verify-backups",
                        "Verify integrity",
                        palette,
                        !self.busy() && self.cache.is_some() && self.local.pair.is_some(),
                        cx,
                        |view, _, cx| view.verify_integrity(cx),
                    ))
                    .child(
                        control(
                            "check-backups",
                            "",
                            palette,
                            !self.busy(),
                            cx,
                            |view, _, cx| view.check(cx),
                        )
                        .w(px(28.))
                        .h(px(28.))
                        .p_0()
                        .bg(gpui::transparent_black())
                        .border_color(gpui::transparent_black())
                        .child(Icon::Refresh.render(if self.busy() {
                            palette.icon_muted
                        } else {
                            palette.icon
                        }))
                        .tooltip(move |_, cx| cx.new(|_| RefreshTooltip(palette)).into()),
                    )
                    .child(control(
                        "import-backups",
                        "Import…",
                        palette,
                        !self.busy() && self.cache.is_some(),
                        cx,
                        |view, _, cx| view.import_files(cx),
                    ))
                    .child(control(
                        "download-backups",
                        label,
                        palette,
                        enabled,
                        cx,
                        |view, _, cx| {
                            if view.cancel.is_some() {
                                view.cancel(cx);
                            } else {
                                view.download(cx);
                            }
                        },
                    )),
            )
            .children(
                self.message
                    .as_ref()
                    .map(|message| div().py_2().text_sm().child(message.clone())),
            )
            .children(self.local_error.as_ref().map(|error| {
                div()
                    .py_2()
                    .text_sm()
                    .text_color(rgb(palette.error))
                    .child(SelectableText::new(
                        gpui::SharedString::from(format!("backup-error-{error}")),
                        error.clone(),
                        palette,
                    ))
            }))
            .children(self.local.warnings.iter().map(|warning| {
                div()
                    .text_sm()
                    .text_color(rgb(palette.error))
                    .child(warning.clone())
            }))
            .children((0..2).map(|index| self.row(index, palette, cx)))
    }
}

/// Maps two files chosen in the dialog to the [ClickHouse, MySQL] pair slots by name.
fn classify_import(paths: &[std::path::PathBuf]) -> Option<[std::path::PathBuf; 2]> {
    if paths.len() != 2 {
        return None;
    }
    let name = |path: &std::path::PathBuf| {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
            .to_lowercase()
    };
    let clickhouse = paths
        .iter()
        .find(|path| name(path).contains("clickhouse"))
        .cloned()?;
    let mysql = paths
        .iter()
        .find(|path| name(path).contains("mysql") || name(path).contains("xbstream"))
        .cloned()?;
    (clickhouse != mysql).then_some([clickhouse, mysql])
}

fn compact_metadata(timestamp: &str, size: u64) -> String {
    let date = chrono::DateTime::parse_from_rfc3339(timestamp)
        .map(|date| {
            date.with_timezone(&chrono::Local)
                .format("%d.%m.%Y")
                .to_string()
        })
        .unwrap_or_else(|_| "Unknown date".into());
    format!("{date} · {}", format_size(size))
}

fn exact_date(timestamp: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(timestamp)
        .map(|date| {
            date.with_timezone(&chrono::Local)
                .format("%d.%m.%Y %H:%M:%S %:z")
                .to_string()
        })
        .unwrap_or_else(|_| timestamp.into())
}

fn detail(
    palette: Palette,
    index: usize,
    label: &'static str,
    value: String,
) -> gpui::Stateful<Div> {
    // Keep long object keys and paths available without widening the page.
    div()
        .id((label, index))
        .w_full()
        .min_w_0()
        .overflow_x_scroll()
        .whitespace_nowrap()
        .child(SelectableText::new(
            gpui::SharedString::from(format!("backup-detail-{index}-{label}")),
            format!("{label}: {value}"),
            palette,
        ))
}

struct RefreshTooltip(Palette);
impl Render for RefreshTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .text_xs()
            .rounded_sm()
            .bg(rgb(self.0.panel_background))
            .text_color(rgb(self.0.text))
            .child("Check for backup updates")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sandbox_core::operations::Operations;
    use sandbox_platform::catalog::Catalog;
    use std::path::PathBuf;

    struct Application {
        root: PathBuf,
        catalog: Catalog,
        service: Arc<Service>,
        operations: Arc<Operations>,
        executor: tokio::runtime::Runtime,
    }
    /// A backup service over a disposable application directory.
    fn application(label: &str) -> anyhow::Result<Application> {
        let root = std::env::temp_dir().join(format!("sandbox-backups-view-{label}"));
        let _ = std::fs::remove_dir_all(&root);
        let executor = tokio::runtime::Runtime::new()?;
        let operations = Operations::new(executor.handle().clone());
        let catalog = Catalog::open(root.join("application.sqlite3"))?;
        let service = Service::new(catalog.clone(), operations.clone())?;
        Ok(Application {
            root,
            catalog,
            service,
            operations,
            executor,
        })
    }
    impl Application {
        fn finish(self) {
            drop(self.service);
            self.executor.block_on(self.operations.join());
            drop(self.executor);
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
    /// Publishes a pair of placeholder archives for a project, the way a
    /// finished download leaves it.
    fn publish(catalog: &Catalog, project: &str, generation: &str) -> anyhow::Result<()> {
        let cache = backup_cache::Cache::for_database(catalog.database.clone())?;
        let directory = cache.directory(generation)?;
        std::fs::create_dir_all(&directory)?;
        let records = backup_cache::FILES
            .iter()
            .map(|name| -> anyhow::Result<_> {
                let path = directory.join(name);
                std::fs::write(&path, b"archive")?;
                let modified = std::fs::metadata(&path)?.modified()?.duration_since(std::time::UNIX_EPOCH)?;
                Ok(serde_json::json!({
                    "key": name,
                    "size": 7,
                    "modified": "2026-01-01T00:00:00Z",
                    "etag": null,
                    "sha256": "",
                    "local_modified": {"seconds": modified.as_secs(), "nanos": modified.subsec_nanos()},
                }))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        // An imported pair's origin is the untagged unit variant: null.
        let manifest = serde_json::json!({"generation": generation, "origin": null, "records": records});
        catalog.save_backup_manifest(project, &manifest.to_string())?;
        Ok(())
    }
    fn view(cx: &mut gpui::TestAppContext, application: &Application) -> gpui::Entity<BackupsView> {
        cx.update(|cx| cx.new(|cx| BackupsView::new(application.service.clone(), ThemeMode::Light, cx)))
    }
    /// What `Workspace::new` does for the project selected at startup.
    fn select(cx: &mut gpui::TestAppContext, view: &gpui::Entity<BackupsView>, id: &str) {
        cx.update(|cx| {
            view.update(cx, |view, cx| {
                view.set_project(
                    &Project {
                        id: id.into(),
                        ..Project::default_project()
                    },
                    cx,
                )
            })
        });
    }
    /// Polls until the view is idle and `done` holds, then for two more turns
    /// of its loop so that late results would have been reported.
    fn settle(
        cx: &mut gpui::TestAppContext,
        view: &gpui::Entity<BackupsView>,
        done: impl Fn(&BackupsView) -> bool,
    ) {
        let mut idle = 0;
        for _ in 0..1000 {
            // The loop turns every 100 ms of real time.
            std::thread::sleep(Duration::from_millis(10));
            cx.executor().run_until_parked();
            let ready = cx.read(|cx| {
                let view = view.read(cx);
                !view.busy() && done(view)
            });
            idle = if ready { idle + 1 } else { 0 };
            if idle == 25 {
                return;
            }
        }
        panic!("The backup checks did not finish");
    }
    /// The published generation, whether both files are valid, and the local
    /// check's error.
    type Shown = (Option<String>, [bool; 2], Option<String>);
    fn shown(cx: &gpui::TestAppContext, view: &gpui::Entity<BackupsView>) -> Shown {
        cx.read(|cx| {
            let view = view.read(cx);
            (
                view.local.pair.as_ref().map(|pair| pair.generation.clone()),
                view.local.valid,
                view.local_error.clone(),
            )
        })
    }

    #[gpui::test]
    async fn a_projects_downloaded_pair_is_shown_at_startup(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let application = application("startup").unwrap();
        publish(&application.catalog, "delta", "pair-1-1-1").unwrap();
        let view = view(cx, &application);
        select(cx, &view, "delta");
        settle(cx, &view, |view| !view.local_loading);
        assert_eq!(
            shown(cx, &view),
            (Some("pair-1-1-1".into()), [true; 2], None),
            "The downloaded pair is shown without pressing refresh"
        );
        cx.update(|_cx| drop(view));
        application.finish();
    }

    #[gpui::test]
    async fn switching_during_a_check_shows_the_new_projects_cache(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let application = application("switch").unwrap();
        publish(&application.catalog, "alpha", "pair-1-1-1").unwrap();
        let view = view(cx, &application);
        select(cx, &view, "alpha");
        settle(cx, &view, |view| !view.local_loading);
        assert_eq!(shown(cx, &view).0.as_deref(), Some("pair-1-1-1"));
        cx.update(|cx| view.update(cx, |view, cx| view.check(cx))); // Alpha is rechecked …
        assert!(cx.read(|cx| view.read(cx).busy()));
        select(cx, &view, "beta"); // … while the user switches to a project without a pair.
        settle(cx, &view, |view| !view.local_loading);
        assert_eq!(
            shown(cx, &view),
            (None, [false; 2], None),
            "The new project is checked for itself; the old check does not block it"
        );
        cx.update(|_cx| drop(view));
        application.finish();
    }

    #[gpui::test]
    async fn a_pair_published_elsewhere_is_shown_without_refresh(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let application = application("prepared").unwrap();
        let view = view(cx, &application);
        select(cx, &view, "delta");
        settle(cx, &view, |view| !view.local_loading);
        assert_eq!(shown(cx, &view).0, None);
        // "Prepare databases" downloaded a pair on its own and announced it.
        publish(&application.catalog, "delta", "pair-1-1-1").unwrap();
        application.service.revision.fetch_add(1, Ordering::Release);
        settle(cx, &view, |view| view.local.pair.is_some());
        assert_eq!(
            shown(cx, &view),
            (Some("pair-1-1-1".into()), [true; 2], None),
            "The announcement rechecks the cache without a refresh click"
        );
        cx.update(|_cx| drop(view));
        application.finish();
    }

    #[gpui::test]
    async fn late_results_of_a_retired_check_are_dropped(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let application = application("late").unwrap();
        publish(&application.catalog, "alpha", "pair-1-1-1").unwrap();
        publish(&application.catalog, "beta", "pair-2-2-2").unwrap();
        let view = view(cx, &application);
        select(cx, &view, "alpha");
        settle(cx, &view, |view| !view.local_loading);
        let retired = cx.read(|cx| view.read(cx).local.pair.clone()).unwrap();
        select(cx, &view, "beta");
        settle(cx, &view, |view| !view.local_loading);
        // Alpha's slow S3 listing and local check report only now.
        cx.update(|cx| {
            view.update(cx, |view, cx| {
                let epoch = view.epoch - 1;
                let stale = Snapshot {
                    pair: Some(retired),
                    valid: [true; 2],
                    warnings: Vec::new(),
                };
                view.handle(Event::Local(epoch, Ok(stale)), cx);
                view.handle(Event::Local(epoch, Err("late failure".into())), cx);
                for index in 0..2 {
                    view.handle(Event::Listed(epoch, index, Err("late failure".into())), cx);
                }
            })
        });
        assert_eq!(
            shown(cx, &view),
            (Some("pair-2-2-2".into()), [true; 2], None),
            "The previous project's results neither replace the pair nor fail the check"
        );
        cx.update(|_cx| drop(view));
        application.finish();
    }
}
