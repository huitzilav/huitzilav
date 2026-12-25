// SPDX-License-Identifier: MPL-2.0
//! HTTP-D44: keep the base workers available for all queues. Extra workers
//! can only take urgent work, even after the burst that created them.
use super::*;

type Spawn = dyn Fn(usize) -> std::io::Result<JoinHandle<()>> + Send + Sync;

#[derive(Default)]
pub(super) struct Workers {
    spawn: Option<Box<Spawn>>,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl Workers {
    pub(super) fn new(
        spawn: impl Fn(usize) -> std::io::Result<JoinHandle<()>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            spawn: Some(Box::new(spawn)),
            ..Self::default()
        }
    }

    pub(super) fn grow(&self, target: usize) -> Result<(), IoError> {
        let Some(spawn) = &self.spawn else {
            return Ok(());
        };
        let mut handles = self.handles.lock().unwrap_or_else(|e| e.into_inner());
        while handles.len() < target {
            let handle = spawn(handles.len())
                .map_err(|e| IoError::Other(format!("failed to spawn fetch worker thread: {e}")))?;
            handles.push(handle);
        }
        Ok(())
    }

    pub(super) fn join(&mut self) {
        for handle in self
            .handles
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            let _ = handle.join();
        }
    }

    #[cfg(test)]
    pub(super) fn count(&self) -> usize {
        self.handles.lock().unwrap().len()
    }

    #[cfg(test)]
    pub(super) fn finished(&self) -> bool {
        self.handles
            .lock()
            .unwrap()
            .iter()
            .all(JoinHandle::is_finished)
    }
}

impl BlockCache {
    pub(super) fn scale_workers(&self, st: &CacheState) {
        let queued =
            st.queues[Priority::Demand as usize].len() + st.queues[Priority::High as usize].len();
        let limit = self.cfg.urgent_fetch_threads as usize;
        if queued == 0 || limit <= self.cfg.fetch_threads.max(1) as usize {
            return;
        }
        // All granules of a single response share one abort flag.
        let busy: HashSet<_> = st
            .in_flight
            .values()
            .filter(|entry| entry.urgent)
            .map(|entry| Arc::as_ptr(&entry.abort))
            .collect();
        // Optional expansion failure leaves the base workers serving the queue.
        let _ = self.workers.grow(limit.min(queued + busy.len()));
    }
}
