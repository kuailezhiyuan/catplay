//! Serialize reset with flash writes on the blocking pool. Read the newest
//! value after taking the file lock so a delayed writer cannot undo a reset.
use super::*;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

pub(crate) struct Preferences(Mutex<PathBuf>);

impl Preferences {
    pub(crate) fn new(link: &CarManager) -> Self {
        Self(Mutex::new(link.config().persist_dir.join("projection-source")))
    }

    pub(crate) fn reset(&self, link: &CarManager, erase_pairings: bool) -> AppResult<()> {
        let path = self.0.lock().expect("source preference mutex poisoned");
        {
            let mut source = link.video_source();
            let s = source
                .selection
                .as_mut()
                .expect("Web starts after source setup");
            s.paired &= !erase_pairings;
            s.save.send_replace(None);
            source.clear_selection(link);
        }
        storage::remove_if_exists(&path, false)?;
        Ok(())
    }

    fn write(&self, rx: &watch::Receiver<Option<Mode>>) -> AppResult<()> {
        let path = self.0.lock().expect("source preference mutex poisoned");
        let mode = *rx.borrow();
        if let Some(mode) = mode {
            storage::atomic_write_if_changed(&path, &serde_json::to_vec(&mode)?, false)?;
        }
        Ok(())
    }

    pub(crate) async fn run(self: Arc<Self>, mut rx: watch::Receiver<Option<Mode>>) -> AppResult<()> {
        while rx.changed().await.is_ok() {
            let store = self.clone();
            let current = rx.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || store.write(&current)).await? {
                log::error!("save projection source: {error:#?}");
            }
        }
        Ok(())
    }
}
