use crate::{Account, Request, rclone::Cancellation};
use adw::prelude::*;
use gtk::gio;
use std::{cell::RefCell, path::PathBuf, rc::Rc, sync::mpsc};

#[derive(Clone)]
pub(crate) struct Controls(Rc<Widgets>);

struct Widgets {
    row: adw::ActionRow,
    sign_in: gtk::Button,
    cancel: gtk::Button,
    account: RefCell<Option<Account>>,
    attempt: RefCell<Option<Attempt>>,
}

struct Attempt {
    worker: Cancellation,
    browser: gio::Cancellable,
    browser_failed: bool,
}

impl Controls {
    pub(crate) fn new() -> Self {
        let row = adw::ActionRow::builder()
            .title("Google account")
            .subtitle("Checking for a saved connection…")
            .build();
        row.set_use_markup(false);
        row.set_subtitle_lines(0);
        let sign_in = gtk::Button::with_label("Sign in with Google");
        sign_in.set_valign(gtk::Align::Center);
        sign_in.set_sensitive(false);
        let cancel = gtk::Button::with_label("Cancel sign-in");
        cancel.set_valign(gtk::Align::Center);
        cancel.set_visible(false);
        row.add_suffix(&sign_in);
        row.add_suffix(&cancel);
        Self(Rc::new(Widgets {
            row,
            sign_in,
            cancel,
            account: RefCell::default(),
            attempt: RefCell::default(),
        }))
    }

    pub(crate) fn row(&self) -> &adw::ActionRow {
        &self.0.row
    }

    pub(crate) fn connect(&self, window: &adw::ApplicationWindow, sender: &mpsc::Sender<Request>) {
        let weak = Rc::downgrade(&self.0);
        let window = window.downgrade();
        let sender = sender.clone();
        self.0.sign_in.connect_clicked(move |_| {
            let (Some(widgets), Some(window)) = (weak.upgrade(), window.upgrade()) else {
                return;
            };
            let controls = Controls(widgets);
            controls.0.sign_in.set_sensitive(false);
            if controls.0.account.borrow().is_some() {
                controls.start(&sender, None);
                return;
            }
            let sender = sender.clone();
            let filter = gtk::FileFilter::new();
            filter.set_name(Some("Google OAuth client JSON"));
            filter.add_pattern("*.json");
            let dialog = gtk::FileDialog::builder()
                .title("Choose the Google OAuth client file")
                .accept_label("Use this file")
                .default_filter(&filter)
                .build();
            dialog.open(
                Some(&window),
                None::<&gio::Cancellable>,
                move |result| match result {
                    Ok(file) => match file.path() {
                        Some(path) => controls.start(&sender, Some(path)),
                        None => controls
                            .show_ready(Some("Choose a client file stored on this computer.")),
                    },
                    Err(error)
                        if error.matches(gtk::DialogError::Dismissed)
                            || error.matches(gtk::DialogError::Cancelled) =>
                    {
                        controls.show_ready(None)
                    }
                    Err(_) => {
                        controls.show_ready(Some("The file chooser could not open. Try again."))
                    }
                },
            );
        });
        let weak = Rc::downgrade(&self.0);
        self.0.cancel.connect_clicked(move |_| {
            if let Some(widgets) = weak.upgrade() {
                let controls = Controls(widgets);
                controls.cancel();
                controls.0.row.set_subtitle("Cancelling sign-in…");
                controls.0.cancel.set_sensitive(false);
            }
        });
    }

    fn start(&self, sender: &mpsc::Sender<Request>, file: Option<PathBuf>) {
        let worker = Cancellation::default();
        if sender.send(Request::SignIn(file, worker.clone())).is_err() {
            self.show_ready(Some("Setup stopped. Reopen the app to try again."));
            return;
        }
        self.0.attempt.replace(Some(Attempt {
            worker,
            browser: gio::Cancellable::new(),
            browser_failed: false,
        }));
        self.0.row.set_subtitle("Preparing Google sign-in…");
        self.0.sign_in.set_visible(false);
        self.0.cancel.set_sensitive(true);
        self.0.cancel.set_visible(true);
    }

    pub(crate) fn loaded(&self, result: Result<Option<Account>, String>) {
        match result {
            Ok(account) => {
                self.0.account.replace(account);
                self.show_ready(None);
            }
            Err(message) => {
                self.0.row.set_subtitle(&message);
                self.0.sign_in.set_sensitive(false);
            }
        }
    }

    pub(crate) fn open_browser(&self, window: &adw::ApplicationWindow, url: &str) {
        let attempt = self.0.attempt.borrow();
        let Some(attempt) = attempt.as_ref() else {
            return;
        };
        if attempt.worker.requested() {
            return;
        }
        self.0
            .row
            .set_subtitle("Finish signing in in your browser, then return here.");
        let weak = Rc::downgrade(&self.0);
        let browser = attempt.browser.clone();
        let expected = browser.clone();
        gtk::UriLauncher::new(url).launch(Some(window), Some(&browser), move |result| {
            if result.is_ok() {
                return;
            }
            if let Some(widgets) = weak.upgrade() {
                let mut current = widgets.attempt.borrow_mut();
                if let Some(attempt) = current.as_mut()
                    && attempt.browser == expected
                    && !attempt.worker.requested()
                {
                    attempt.browser_failed = true;
                    attempt.worker.request();
                }
            }
        });
    }

    pub(crate) fn finished(&self, result: Result<Account, String>) {
        let attempt = self.0.attempt.take();
        if let Some(attempt) = &attempt {
            attempt.browser.cancel();
        }
        match result {
            Ok(account) => {
                self.0.account.replace(Some(account));
                self.show_ready(None);
            }
            Err(_) if attempt.is_some_and(|attempt| attempt.browser_failed) => self.show_ready(
                Some("Could not open your browser. Check your default browser and try again."),
            ),
            Err(message) => self.show_ready(Some(&message)),
        }
    }

    pub(crate) fn cancel(&self) {
        if let Some(attempt) = self.0.attempt.borrow().as_ref() {
            attempt.worker.request();
            attempt.browser.cancel();
        }
    }

    fn show_ready(&self, message: Option<&str>) {
        let account = self.0.account.borrow();
        let saved = account
            .as_ref()
            .map(|account| format!("Saved connection for {}", account.label));
        let subtitle = match (message, saved) {
            (Some(message), Some(saved)) => format!("{message}\n{saved}"),
            (Some(message), None) => message.to_owned(),
            (None, Some(saved)) => saved,
            (None, None) => {
                "This development build needs the Google OAuth client file for first sign-in."
                    .into()
            }
        };
        self.0.row.set_subtitle(&subtitle);
        self.0.sign_in.set_label(if account.is_some() {
            "Sign in again"
        } else {
            "Sign in with Google"
        });
        self.0.cancel.set_visible(false);
        self.0.sign_in.set_visible(true);
        self.0.sign_in.set_sensitive(true);
    }
}
