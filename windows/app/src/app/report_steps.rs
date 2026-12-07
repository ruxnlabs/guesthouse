//! The report page's steps: the report prepared from what the window knows, then sent, saved to a
//! file, or taken to an issue, and started over.

use super::*;

impl Main {
    pub(super) fn prepare_report(&mut self) {
        if !self.live || !matches!(self.report.stage, ReportStage::Writing { .. }) {
            return;
        }
        self.report.stage = ReportStage::Preparing;
        report::prepare(self.asked(), self.window.clone());
    }

    pub(super) fn ready(&mut self) -> Option<&mut Ready> {
        match &mut self.report.stage {
            ReportStage::Ready(ready) => Some(ready),
            _ => None,
        }
    }

    pub(super) fn send_report(&mut self) {
        let live = self.live;
        let window = self.window.clone();
        let Some(ready) = self.ready().filter(|ready| !ready.sending && ready.id.is_none()) else { return };
        if !live {
            return;
        }
        ready.sending = true;
        ready.problem = None;
        report::send(&ready.prepared, window);
    }

    pub(super) fn save_report(&mut self) {
        let (hwnd, live, window) = (self.hwnd(), self.live, self.window.clone());
        let Some(ready) = self.ready() else { return };
        if !live {
            return;
        }
        let prepared = ready.prepared.clone();
        let name = prepared
            .archive
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "guesthouse-report.tar.gz".to_owned());
        let failed = window.clone();
        let opened = crate::system::pick_save(hwnd, &name, move |path| {
            // Nothing chosen is nothing to say.
            if let Some(path) = path {
                let _ = window.tell(Message::ReportSaved(report::save(&prepared, &path)));
            }
        });
        if !opened {
            let words = "The save dialog didn't open.".to_owned();
            let _ = failed.tell(Message::ReportSaved(Err(words)));
        }
    }

    pub(super) fn open_issue(&mut self) {
        let link = match &self.report.stage {
            ReportStage::Ready(Ready { id: Some(id), prepared, .. }) => issue_link(id, &prepared.summary),
            _ => return,
        };
        if self.live
            && let Err(words) = crate::system::open_link(&link)
        {
            self.tell(words, true);
        }
    }

    pub(super) fn start_over(&mut self) {
        let busy = match &self.report.stage {
            ReportStage::Preparing => true,
            ReportStage::Ready(ready) => ready.sending,
            ReportStage::Writing { .. } => false,
        };
        if busy {
            return;
        }
        if self.live {
            report::clear();
        }
        self.report = ReportPage::default();
    }
}
