//! Thin desktop adapter over the host-owned restore and undo-restore workflows.
use crate::backup::Pick;
use crate::config::Server;
use crate::ui::App;
use std::path::Path;

#[cfg(test)]
pub(super) use crate::engine::restore::keep_set_aside;

#[cfg(test)]
pub(super) fn undo_last_restore(engine: &crate::engine::Engine, index: usize) -> Result<String, String> {
    let server = engine.server(index).ok_or("That server is gone")?;
    crate::engine::restore::undo_last_restore(engine, &server.endpoint)
}

#[cfg(test)]
pub(super) fn set_aside_waiting(
    engine: &crate::engine::Engine,
    index: usize,
    targets: &crate::backup::Targets,
    settings: &[&str],
    count: usize,
) -> bool {
    let Some(server) = engine.server(index) else {
        return false;
    };
    crate::engine::restore::set_aside_waiting(engine, &server.endpoint, targets, settings, count).is_ok()
}

impl App {
    fn can_start_restore(&self) -> bool {
        if self.removal_preparing() {
            self.engine.toast_only_with(
                crate::notices::Tone::Info,
                "Wait for the install removal check to finish or cancel it first",
            );
            return false;
        }
        !self.backups.restore_running()
    }

    #[cfg(test)]
    pub(super) fn start_restore_work(
        &mut self,
        server: Server,
        work: impl FnOnce(&std::sync::Arc<crate::engine::Engine>, &Server) -> Result<String, String> + Send + 'static,
    ) -> bool {
        if !self.can_start_restore() {
            return false;
        }
        match self.engine.start_restore_task(&server.endpoint, work) {
            Ok(handle) => {
                self.backups.track_restore(handle.done);
                true
            }
            Err(why) => {
                self.engine.toast_only_with(crate::notices::Tone::Bad, why);
                false
            }
        }
    }

    pub(super) fn restore_now(&mut self, server: Server, path: &Path, pick: Pick, allow_other: bool) -> bool {
        if !self.can_start_restore() {
            return false;
        }
        match self.engine.start_restore(&server.endpoint, path.to_path_buf(), pick, allow_other) {
            Ok(handle) => {
                self.backups.track_restore(handle.done);
                true
            }
            Err(why) => {
                self.engine.toast_only_with(crate::notices::Tone::Bad, why);
                false
            }
        }
    }

    pub(super) fn undo_restore(&mut self, server: Server) -> bool {
        if !self.can_start_restore() {
            return false;
        }
        match self.engine.start_undo_restore(&server.endpoint) {
            Ok(handle) => {
                self.backups.track_restore(handle.done);
                true
            }
            Err(why) => {
                self.engine.toast_only_with(crate::notices::Tone::Bad, why);
                false
            }
        }
    }
}
