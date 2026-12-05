use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use tauri::{AppHandle, RunEvent};

/// Tauri continues to own the existing services, but does not construct a
/// WebView. Its event loop lives on a separate thread from the GPUI window.
pub(super) struct Backend {
    pub(super) app: AppHandle,
    worker: Option<JoinHandle<()>>,
}

impl Backend {
    pub(super) fn start() -> Result<Self, String> {
        let (ready, response) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("polycode-backend".into())
            .spawn(move || {
                let mut context = tauri::generate_context!();
                context.config_mut().app.windows.clear();
                let app = crate::backend_builder()
                    .any_thread()
                    .setup(crate::initialize_backend)
                    .build(context);
                match app {
                    Ok(app) => {
                        let mut ready = Some(ready);
                        app.run_return(move |handle, event| {
                            if matches!(event, RunEvent::Ready) {
                                if let Some(ready) = ready.take() {
                                    let _ = ready.send(Ok(handle.clone()));
                                }
                            }
                        });
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error.to_string()));
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        let app = response
            .recv()
            .map_err(|_| "The PolyCode backend stopped during startup".to_string())??;
        Ok(Self {
            app,
            worker: Some(worker),
        })
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        crate::reap_harness_children(&self.app);
        self.app.exit(0);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
