use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use gpui::{prelude::*, Context, PromptLevel, Window};

use super::Workspace;

impl Workspace {
    pub(super) fn request_close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing_window {
            return;
        }
        self.closing_window = true;
        let active = !self.turns.is_empty();
        let unsaved = self.notes.has_unsaved_work(cx)
            || self.files.has_unsaved_work(cx)
            || self
                .nav
                .projects_state
                .values()
                .any(|project| project.files.has_unsaved_work(cx));
        let description = match (active, unsaved) {
            (true, true) => Some("Running turns will stop, and PolyCode will save their local transcripts. Unsaved file and note edits may be lost."),
            (true, false) => Some("Running turns will stop. PolyCode will save their local transcripts for recovery."),
            (false, true) => Some("Unsaved file and note edits may be lost."),
            (false, false) => None,
        };
        let confirm = description.map(|description| {
            window.prompt(
                PromptLevel::Warning,
                "Close PolyCode?",
                Some(description),
                &["Cancel", "Close"],
                cx,
            )
        });
        cx.spawn_in(window, async move |view, cx| {
            if let Some(confirm) = confirm {
                if !matches!(confirm.await, Ok(1)) {
                    let _ = view.update_in(cx, |this, _, cx| {
                        this.closing_window = false;
                        let queued: Vec<_> = this.queues.keys().cloned().collect();
                        for id in queued { this.dispatch_queue(&id, cx); }
                        cx.notify();
                    });
                    return;
                }
            }
            let started = view.update_in(cx, |this, window, cx| {
                this.focus.focus(window, cx);
                for turn in this.turns.values_mut() {
                    turn.interrupt();
                }
            });
            if started.is_err() { return; }
            let executor = cx.background_executor().clone();
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                let busy = view.read_with(cx, |this, _| !this.turns.is_empty() || !this.saving_sessions.is_empty());
                if !matches!(busy, Ok(true)) { break; }
                executor.timer(Duration::from_millis(40)).await;
            }

            // Streaming and completed turns can update the layout while the save runs.
            for _ in 0..3 {
                let snapshot = view.update_in(cx, |this, _, cx| {
                    let save = this.flush_workspace(cx);
                    (save, this.layout_revision.load(Ordering::Acquire))
                });
                let Ok((save, revision)) = snapshot else { return };
                if let Some(save) = save {
                    if let Err(error) = save.await {
                        let _ = view.update_in(cx, |this, _, cx| {
                            this.error = Some(format!("Could not save the workspace before closing. {error}"));
                            this.closing_window = false;
                            cx.notify();
                        });
                        return;
                    }
                }
                let closed = view.update_in(cx, |this, window, _| {
                    if this.layout_revision.load(Ordering::Acquire) != revision { return false; }
                    window.remove_window();
                    true
                });
                if !matches!(closed, Ok(false)) { return; }
            }
            let _ = view.update_in(cx, |this, _, cx| {
                this.error = Some("The workspace was still changing when PolyCode tried to close. Try closing again.".into());
                this.closing_window = false;
                cx.notify();
            });
        }).detach();
    }
}
