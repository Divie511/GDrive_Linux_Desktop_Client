use crate::Request;
use adw::prelude::*;
use drive_desktop::{
    google::first_sync::{Review, Status},
    rclone::{Cancellation, Outcome},
};
use gtk::glib;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::mpsc,
    time::Duration,
};

const FIRST_SYNC_COMPLETE: &str = "First sync complete. Changes can now sync both ways.";
const AUTOMATIC_INTERVAL: Duration = Duration::from_secs(120);

#[derive(Clone, Copy)]
pub(crate) enum Pass {
    First,
    Normal,
}

#[derive(Clone)]
pub(crate) struct Controls(Rc<Widgets>);

struct Widgets {
    row: adw::ActionRow,
    review: gtk::Button,
    sync_now: gtk::Button,
    stop: gtk::Button,
    automatic: adw::SwitchRow,
    auto_enabled: Cell<bool>,
    timer: RefCell<Option<glib::SourceId>>,
    attempt: RefCell<Option<Cancellation>>,
    status: RefCell<Option<Status>>,
    locked: Cell<bool>,
}

impl Controls {
    pub(crate) fn new() -> Self {
        let row = adw::ActionRow::builder()
            .title("First sync")
            .subtitle("Checking setup…")
            .build();
        row.set_use_markup(false);
        row.set_subtitle_lines(0);
        let review = gtk::Button::with_label("Review first sync");
        review.set_sensitive(false);
        review.set_valign(gtk::Align::Center);
        let sync_now = gtk::Button::with_label("Sync now");
        sync_now.set_visible(false);
        sync_now.set_valign(gtk::Align::Center);
        let stop = gtk::Button::with_label("Cancel");
        stop.set_visible(false);
        stop.set_valign(gtk::Align::Center);
        row.add_suffix(&review);
        row.add_suffix(&sync_now);
        row.add_suffix(&stop);
        let automatic = adw::SwitchRow::builder()
            .title("Automatic sync")
            .subtitle("Checks every two minutes while this window is open. Changes and deletions sync both ways.")
            .visible(false)
            .build();
        Self(Rc::new(Widgets {
            row,
            review,
            sync_now,
            stop,
            automatic,
            auto_enabled: Cell::new(false),
            timer: RefCell::default(),
            attempt: RefCell::default(),
            status: RefCell::default(),
            locked: Cell::new(false),
        }))
    }

    pub(crate) fn row(&self) -> &adw::ActionRow {
        &self.0.row
    }

    pub(crate) fn automatic_row(&self) -> &adw::SwitchRow {
        &self.0.automatic
    }

    pub(crate) fn can_change_folders(&self) -> bool {
        !self.0.locked.get()
    }

    pub(crate) fn connect(&self, requests: &mpsc::Sender<Request>) {
        let controls = Rc::downgrade(&self.0);
        let review_requests = requests.clone();
        self.0.review.connect_clicked(move |_| {
            let Some(widgets) = controls.upgrade() else {
                return;
            };
            let controls = Controls(widgets);
            let cancel = Cancellation::default();
            if review_requests
                .send(Request::ReviewSync(cancel.clone()))
                .is_ok()
            {
                controls.0.attempt.replace(Some(cancel));
                controls.busy("Checking the folders…", "Cancel");
            } else {
                controls
                    .0
                    .row
                    .set_subtitle("Setup stopped. Reopen the app to try again.");
            }
        });
        let controls = Rc::downgrade(&self.0);
        let sync_requests = requests.clone();
        self.0.sync_now.connect_clicked(move |_| {
            if let Some(widgets) = controls.upgrade() {
                Controls(widgets).request_normal(&sync_requests);
            }
        });
        let controls = Rc::downgrade(&self.0);
        let requests = requests.clone();
        self.0.automatic.connect_active_notify(move |row| {
            let Some(widgets) = controls.upgrade() else {
                return;
            };
            let controls = Controls(widgets);
            if row.is_active() == controls.0.auto_enabled.get() {
                return;
            }
            controls.cancel_timer();
            row.set_sensitive(false);
            if requests
                .send(Request::SetAutomatic(row.is_active()))
                .is_err()
            {
                controls.update_automatic(Err(
                    "Could not save the automatic sync setting. Reopen the app to try again."
                        .into(),
                ));
            }
        });
        let controls = Rc::downgrade(&self.0);
        self.0.stop.connect_clicked(move |_| {
            if let Some(widgets) = controls.upgrade() {
                let controls = Controls(widgets);
                controls.cancel();
                controls.0.row.set_subtitle("Stopping…");
                controls.0.stop.set_sensitive(false);
            }
        });
    }

    pub(crate) fn update_automatic(&self, result: Result<bool, String>) {
        match result {
            Ok(enabled) => self.0.auto_enabled.set(enabled),
            Err(message) => self.0.row.set_subtitle(&message),
        }
        self.0.automatic.set_active(self.0.auto_enabled.get());
        self.0.automatic.set_sensitive(true);
    }

    pub(crate) fn schedule(&self, requests: &mpsc::Sender<Request>) {
        self.cancel_timer();
        if !self.0.auto_enabled.get() || !self.ready() || self.0.attempt.borrow().is_some() {
            return;
        }
        let widgets = Rc::downgrade(&self.0);
        let requests = requests.clone();
        let source = glib::timeout_add_local_once(AUTOMATIC_INTERVAL, move || {
            if let Some(widgets) = widgets.upgrade() {
                let controls = Controls(widgets);
                controls.0.timer.take();
                controls.request_normal(&requests);
            }
        });
        self.0.timer.replace(Some(source));
    }

    pub(crate) fn cancel_timer(&self) {
        if let Some(source) = self.0.timer.take() {
            source.remove();
        }
    }

    fn ready(&self) -> bool {
        matches!(*self.0.status.borrow(), Some(Status::Ready))
    }

    fn request_normal(&self, requests: &mpsc::Sender<Request>) {
        if !self.ready() || self.0.attempt.borrow().is_some() {
            return;
        }
        self.cancel_timer();
        let cancel = Cancellation::default();
        if requests.send(Request::RunSync(cancel.clone())).is_ok() {
            self.0.attempt.replace(Some(cancel));
            self.busy("Checking your folders…", "Cancel");
        } else {
            self.idle(Some("Sync stopped. Reopen the app to try again."));
        }
    }

    pub(crate) fn update(&self, status: Result<Status, String>, message: Option<&str>) {
        match status {
            Ok(status) => {
                self.0.locked.set(status.folders_locked());
                self.0.status.replace(Some(status));
                if self.0.attempt.borrow().is_none() {
                    self.idle(message);
                }
            }
            Err(message) => {
                self.0.locked.set(true);
                self.0.status.take();
                self.idle(Some(&message));
            }
        }
    }

    pub(crate) fn review(
        &self,
        window: &adw::ApplicationWindow,
        requests: &mpsc::Sender<Request>,
        result: Result<Review, String>,
    ) {
        let cancelled = self
            .0
            .attempt
            .borrow()
            .as_ref()
            .is_none_or(Cancellation::requested);
        self.0.attempt.take();
        if cancelled {
            self.idle(Some("First sync cancelled."));
            return;
        }
        let review = match result {
            Ok(review) => review,
            Err(message) => {
                self.idle(Some(&message));
                return;
            }
        };
        self.0.stop.set_visible(false);
        let dialog = adw::AlertDialog::builder()
            .heading("Start first sync?")
            .body(format!("From Google Drive\n{}\n\nTo this computer\n{}\n\nThis creates the first local copy. Leave the destination folder alone until sync finishes. Google Docs, Sheets, Slides and Drive shortcuts stay online. Future two-way sync can carry edits and deletions in both directions.",
                review.drive_path, review.local_path.display()))
            .build();
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("start", "Start first sync");
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        dialog.set_response_appearance("start", adw::ResponseAppearance::Suggested);
        let controls = self.clone();
        let requests = requests.clone();
        dialog.connect_response(None, move |_, response| {
            if response != "start" {
                controls.idle(None);
                return;
            }
            let cancel = Cancellation::default();
            if requests.send(Request::StartSync(cancel.clone())).is_ok() {
                controls.0.attempt.replace(Some(cancel));
                controls.busy("Rechecking the folders before starting…", "Cancel");
            } else {
                controls.idle(Some("Setup stopped. Reopen the app to try again."));
            }
        });
        dialog.present(Some(window));
    }

    pub(crate) fn started(&self, pass: Pass) {
        self.0.locked.set(true);
        if self
            .0
            .attempt
            .borrow()
            .as_ref()
            .is_some_and(Cancellation::requested)
        {
            self.0.row.set_subtitle("Stopping…");
        } else {
            self.busy(
                match pass {
                    Pass::First => "First sync is running. Leave the destination folder as it is until it finishes.",
                    Pass::Normal => "Syncing changes between this computer and Google Drive…",
                },
                "Stop sync",
            );
        }
    }

    pub(crate) fn finished(
        &self,
        pass: Pass,
        result: Result<Outcome, String>,
        status: Result<Status, String>,
    ) {
        self.0.attempt.take();
        let message = match (pass, result) {
            (_, Err(message)) => message,
            (Pass::First, Ok(Outcome::Success)) => FIRST_SYNC_COMPLETE.into(),
            (Pass::First, Ok(_)) => "First sync stopped before completing. Open the local folder to review the downloaded files.".into(),
            (Pass::Normal, Ok(Outcome::Success)) => "Sync complete. Changes and deletions sync both ways.".into(),
            (Pass::Normal, Ok(Outcome::Cancelled)) if matches!(status, Ok(Status::Ready)) => "Sync cancelled before any transfer.".into(),
            (Pass::Normal, Ok(_)) => "Sync stopped before completing. Review the files on this computer and in Google Drive.".into(),
        };
        self.update(status, Some(&message));
    }

    pub(crate) fn cancel(&self) {
        if let Some(cancel) = self.0.attempt.borrow().as_ref() {
            cancel.request();
        }
    }

    fn busy(&self, message: &str, stop_label: &str) {
        self.0.row.set_subtitle(message);
        self.0.review.set_sensitive(false);
        self.0.sync_now.set_sensitive(false);
        self.0.stop.set_label(stop_label);
        self.0.stop.set_visible(true);
        self.0.stop.set_sensitive(true);
    }

    fn idle(&self, message: Option<&str>) {
        let status = self.0.status.borrow();
        let fallback = match *status {
            Some(Status::ChooseDriveFolder) => "Choose a folder in My Drive to continue.",
            Some(Status::ChooseLocalFolder) => {
                "Choose an empty folder on this computer to continue."
            }
            Some(Status::CanReview) => "Review both folders before downloading the first copy.",
            Some(Status::Ready) => "Changes and deletions sync both ways.",
            Some(Status::Held) => {
                "Sync needs review. Check your files on this computer and in Google Drive."
            }
            None => "Sync setup needs attention.",
        };
        self.0.row.set_subtitle(message.unwrap_or(fallback));
        let ready = matches!(*status, Some(Status::Ready));
        self.0.row.set_title(if self.0.locked.get() {
            "Sync"
        } else {
            "First sync"
        });
        self.0.sync_now.set_visible(ready);
        self.0.sync_now.set_sensitive(ready);
        self.0.automatic.set_visible(ready);
        self.0
            .review
            .set_sensitive(matches!(*status, Some(Status::CanReview)));
        self.0.review.set_visible(!self.0.locked.get());
        self.0.stop.set_visible(false);
    }
}
