use adw::prelude::*;
use drive_desktop::google::first_sync::{self, Review, Status};
use drive_desktop::google::online;
use drive_desktop::google::picker;
use drive_desktop::google::{self, Account, SyncEvent, sync as drive_sync};
use drive_desktop::rclone;
use drive_desktop::state;
use gtk::{gio, glib};
use std::{cell::RefCell, path::PathBuf, rc::Rc, sync::mpsc, thread::JoinHandle};

mod drive_picker;
mod online_documents;
mod sign_in;
mod sync_setup;

enum Request {
    CheckEngine,
    SaveFolder(PathBuf),
    SignIn(Option<PathBuf>, rclone::Cancellation),
    BrowseDrive(
        picker::Action,
        rclone::Cancellation,
        drive_picker::ReplySender,
    ),
    ReviewSync(rclone::Cancellation),
    StartSync(rclone::Cancellation),
    RunSync(rclone::Cancellation),
    SetAutomatic(bool),
    ListOnlineDocuments(rclone::Cancellation, online_documents::ReplySender),
    SaveShortcut(
        online::DocumentLink,
        async_channel::Sender<Result<(), String>>,
    ),
    Shutdown,
}

enum Event {
    Loaded(Option<PathBuf>),
    StorageError(String),
    Engine(Result<String, String>),
    Folder(Result<PathBuf, String>),
    SavedAccount(Result<Option<Account>, String>),
    SavedDriveFolder(Result<Option<online::FolderLink>, String>),
    OpenGoogle(String),
    SignedIn(Result<Account, String>),
    SyncStatus(Result<Status, String>),
    SyncReview(Result<Review, String>),
    SyncStarted(sync_setup::Pass),
    SyncProgress(rclone::TransferProgress),
    SyncFinished(
        sync_setup::Pass,
        Result<rclone::Outcome, String>,
        Result<Status, String>,
    ),
    Automatic(Result<bool, String>),
}

fn main() -> glib::ExitCode {
    let app = adw::Application::builder()
        .application_id("io.github.drive_desktop.PreAlpha")
        .build();
    let workers = Rc::new(RefCell::new(Vec::new()));
    let active_workers = workers.clone();
    app.connect_activate(move |app| {
        if let Some(window) = app.active_window() {
            window.present();
        } else {
            active_workers.borrow_mut().push(build_window(app));
        }
    });
    let result = app.run();
    // Finish the bounded engine probe and reap its child before exiting.
    for (requests, worker) in workers.borrow_mut().drain(..) {
        let _ = requests.send(Request::Shutdown);
        let _ = worker.join();
    }
    result
}

fn build_window(app: &adw::Application) -> (mpsc::Sender<Request>, JoinHandle<()>) {
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Drive — Pre-alpha")
        .default_width(620)
        .default_height(610)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());

    let content = gtk::Box::new(gtk::Orientation::Vertical, 24);
    content.set_margin_top(28);
    content.set_margin_bottom(28);
    content.set_margin_start(24);
    content.set_margin_end(24);
    let icon = gtk::Image::from_icon_name("folder-remote-symbolic");
    icon.set_pixel_size(64);
    content.append(&icon);
    let title = gtk::Label::new(Some("Your Drive, on this computer"));
    title.add_css_class("title-1");
    title.set_wrap(true);
    content.append(&title);
    let intro = gtk::Label::new(Some(
        "Choose a folder in My Drive and where to keep its files on this computer.",
    ));
    intro.set_wrap(true);
    intro.set_justify(gtk::Justification::Center);
    content.append(&intro);

    let group = adw::PreferencesGroup::new();
    group.set_title("Set up your computer");
    let account = sign_in::Controls::new();
    group.add(account.row());
    let engine = adw::ActionRow::builder()
        .title("Sync engine")
        .subtitle("Checking availability…")
        .build();
    engine.set_subtitle_lines(0);
    engine.set_use_markup(false);
    let check = gtk::Button::with_label("Check again");
    check.set_valign(gtk::Align::Center);
    check.set_sensitive(false);
    engine.add_suffix(&check);
    group.add(&engine);
    let drive_folder = adw::ActionRow::builder()
        .title("Drive folder")
        .subtitle("Connect your Google account to browse My Drive.")
        .build();
    drive_folder.set_subtitle_lines(0);
    drive_folder.set_use_markup(false);
    let choose_drive = gtk::Button::with_label("Choose Drive folder");
    choose_drive.set_valign(gtk::Align::Center);
    choose_drive.set_sensitive(false);
    drive_folder.add_suffix(&choose_drive);
    group.add(&drive_folder);
    let folder = adw::ActionRow::builder()
        .title("Local folder")
        .subtitle("Choose an empty folder for your downloaded files.")
        .build();
    folder.set_subtitle_lines(0);
    folder.set_use_markup(false);
    let choose = gtk::Button::with_label("Choose folder");
    choose.set_valign(gtk::Align::Center);
    choose.set_sensitive(false);
    folder.add_suffix(&choose);
    group.add(&folder);
    let sync = sync_setup::Controls::new();
    group.add(sync.row());
    group.add(sync.progress_row());
    group.add(sync.automatic_row());
    content.append(&group);
    let documents = online_documents::Controls::new();
    content.append(documents.group());

    let notice = gtk::Label::new(Some(
        "Start with a Drive folder that contains a disposable test file.",
    ));
    notice.set_wrap(true);
    notice.add_css_class("dim-label");
    content.append(&notice);
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&content)
        .build();
    let clamp = adw::Clamp::builder()
        .maximum_size(700)
        .child(&scroll)
        .build();
    toolbar.set_content(Some(&clamp));
    window.set_content(Some(&toolbar));

    let (requests, receiver) = mpsc::channel();
    let (events, incoming) = async_channel::unbounded();
    let worker = std::thread::spawn(move || {
        let store = state::data_directory().and_then(|path| state::Store::open(&path));
        let mut store = match store {
            Ok(store) => {
                match store.folder() {
                    Ok(folder) => {
                        let _ = events.send_blocking(Event::Loaded(folder));
                    }
                    Err(error) => {
                        let _ = events.send_blocking(Event::StorageError(error.to_string()));
                        return;
                    }
                }
                store
            }
            Err(error) => {
                let _ = events.send_blocking(Event::StorageError(error.to_string()));
                return;
            }
        };
        let _ = events.send_blocking(Event::SavedAccount(
            google::saved_account(&store).map_err(|error| error.to_string()),
        ));
        let _ = events.send_blocking(Event::SavedDriveFolder(
            online::saved_folder(&store).map_err(|error| error.to_string()),
        ));
        let _ = events.send_blocking(Event::Engine(
            rclone::check_engine().map_err(|error| error.to_string()),
        ));
        let mut drive_picker = None;
        let mut prepared = None;
        let load_sync_status =
            |store: &state::Store| first_sync::status(store).map_err(|e| e.to_string());
        let send_sync_status = |store: &state::Store| {
            let _ = events.send_blocking(Event::SyncStatus(load_sync_status(store)));
        };
        let send_sync_event = |pass, event| {
            let event = match event {
                SyncEvent::Started => Event::SyncStarted(pass),
                SyncEvent::Progress(progress) => Event::SyncProgress(progress),
            };
            let _ = events.send_blocking(event);
        };
        send_sync_status(&store);
        let _ = events.send_blocking(Event::Automatic(
            drive_sync::automatic_enabled(&store).map_err(|error| error.to_string()),
        ));
        while let Ok(request) = receiver.recv() {
            let event = match request {
                Request::Shutdown => break,
                Request::CheckEngine => {
                    Event::Engine(rclone::check_engine().map_err(|error| error.to_string()))
                }
                Request::SaveFolder(path) => {
                    let result = store.save_folder(&path).map_err(|error| error.to_string());
                    send_sync_status(&store);
                    Event::Folder(result)
                }
                Request::SignIn(path, cancel) => {
                    let result = google::sign_in(&store, path.as_deref(), &cancel, |url| {
                        events
                            .send_blocking(Event::OpenGoogle(url))
                            .map_err(|_| anyhow::anyhow!("The sign-in window closed."))
                    })
                    .map_err(|error| error.to_string());
                    if result.is_ok() {
                        send_sync_status(&store);
                        let _ = events.send_blocking(Event::SavedDriveFolder(
                            online::saved_folder(&store).map_err(|error| error.to_string()),
                        ));
                    }
                    Event::SignedIn(result)
                }
                Request::BrowseDrive(action, cancel, reply) => {
                    let result = picker::handle(&mut drive_picker, &store, action, &cancel)
                        .map_err(|error| error.to_string());
                    if matches!(result, Ok(picker::Reply::Saved(_))) {
                        send_sync_status(&store);
                        let _ = events.send_blocking(Event::SavedDriveFolder(
                            online::saved_folder(&store).map_err(|error| error.to_string()),
                        ));
                    }
                    let _ = reply.send_blocking(result);
                    continue;
                }
                Request::ListOnlineDocuments(cancel, reply) => {
                    let result =
                        online::list_documents(&store, &cancel).map_err(|error| error.to_string());
                    let _ = reply.send_blocking(result);
                    continue;
                }
                Request::SaveShortcut(document, reply) => {
                    let result = online::save_shortcut(&store, &document)
                        .map(|_| ())
                        .map_err(|error| error.to_string());
                    let _ = reply.send_blocking(result);
                    continue;
                }
                Request::ReviewSync(cancel) => {
                    prepared = None;
                    Event::SyncReview(
                        first_sync::prepare(&store, &cancel)
                            .map(|plan| {
                                let review = plan.review.clone();
                                prepared = Some(plan);
                                review
                            })
                            .map_err(|e| e.to_string()),
                    )
                }
                Request::StartSync(cancel) => {
                    let pass = sync_setup::Pass::First;
                    let result = match prepared.take() {
                        Some(plan) => first_sync::start(&mut store, plan, &cancel, |event| {
                            send_sync_event(pass, event);
                        })
                        .map_err(|e| e.to_string()),
                        None => Err("Open the first sync review again before starting.".into()),
                    };
                    Event::SyncFinished(pass, result, load_sync_status(&store))
                }
                Request::RunSync(cancel) => {
                    let pass = sync_setup::Pass::Normal;
                    let result = drive_sync::run(&mut store, &cancel, |event| {
                        send_sync_event(pass, event);
                    })
                    .map_err(|error| error.to_string());
                    Event::SyncFinished(pass, result, load_sync_status(&store))
                }
                Request::SetAutomatic(enabled) => Event::Automatic(
                    drive_sync::set_automatic(&store, enabled)
                        .map(|()| enabled)
                        .map_err(|_| "Could not save the automatic sync setting.".into()),
                ),
            };
            if events.send_blocking(event).is_err() {
                break;
            }
        }
    });
    account.connect(&window, &requests);
    documents.connect(&requests);
    sync.connect(&requests);
    let browsing = drive_picker::connect(&choose_drive, &window, &drive_folder, &requests);

    check.connect_clicked(glib::clone!(
        #[strong]
        requests,
        #[weak]
        engine,
        move |button| {
            button.set_sensitive(false);
            engine.set_subtitle("Checking availability…");
            if requests.send(Request::CheckEngine).is_err() {
                engine.set_subtitle("Setup stopped. Close and reopen the app to try again.");
            }
        }
    ));
    choose.connect_clicked(glib::clone!(
        #[strong]
        requests,
        #[weak]
        window,
        #[weak]
        notice,
        move |button| {
            button.set_sensitive(false);
            let dialog = gtk::FileDialog::builder()
                .title("Choose an empty folder")
                .accept_label("Choose folder")
                .build();
            dialog.select_folder(
                Some(&window),
                None::<&gio::Cancellable>,
                glib::clone!(
                    #[weak]
                    button,
                    #[weak]
                    notice,
                    #[strong]
                    requests,
                    move |result| match result {
                        Ok(file) => match file.path() {
                            Some(path) => {
                                notice.set_label("Checking this folder…");
                                if requests.send(Request::SaveFolder(path)).is_err() {
                                    notice.set_label(
                                        "Setup stopped. Close and reopen the app to try again.",
                                    );
                                }
                            }
                            None => {
                                notice.set_label("Choose a folder stored on this computer.");
                                button.set_sensitive(true);
                            }
                        },
                        Err(error) => {
                            if !error.matches(gtk::DialogError::Dismissed)
                                && !error.matches(gtk::DialogError::Cancelled)
                            {
                                notice.set_label(&format!(
                                    "Could not open the folder chooser. {error}"
                                ));
                            }
                            button.set_sensitive(true);
                        }
                    }
                ),
            );
        }
    ));

    let closing_account = account.clone();
    let closing_sync = sync.clone();
    let closing_documents = documents.clone();
    let weak_window = window.downgrade();
    let event_task = glib::spawn_future_local(glib::clone!(
        #[weak]
        drive_folder,
        #[weak]
        choose_drive,
        #[weak]
        engine,
        #[weak]
        folder,
        #[weak]
        check,
        #[weak]
        choose,
        #[weak]
        notice,
        #[strong]
        requests,
        async move {
            while let Ok(event) = incoming.recv().await {
                match event {
                    Event::Loaded(path) => {
                        choose.set_sensitive(true);
                        if let Some(path) = path {
                            folder.set_subtitle(&path.to_string_lossy());
                            notice.set_label("Your local folder choice is saved.");
                        }
                    }
                    Event::StorageError(error) => {
                        notice.set_label(&format!("Could not load setup. {error}"));
                        engine.set_subtitle("Setup needs attention.");
                        check.set_sensitive(false);
                        choose.set_sensitive(false);
                    }
                    Event::Engine(result) => {
                        engine.set_subtitle(&match result {
                            Ok(version) => {
                                format!("{version} ready.")
                            }
                            Err(message) => message,
                        });
                        check.set_sensitive(true);
                    }
                    Event::Folder(result) => {
                        match result {
                            Ok(path) => {
                                folder.set_subtitle(&path.to_string_lossy());
                                notice.set_label("Local folder saved.");
                            }
                            Err(message) => notice.set_label(&message),
                        }
                        choose.set_sensitive(sync.can_change_folders());
                    }
                    Event::SavedAccount(result) => {
                        let signed_in = result.as_ref().is_ok_and(Option::is_some);
                        choose_drive.set_sensitive(signed_in);
                        if signed_in {
                            drive_folder.set_subtitle("Choose a folder inside My Drive.");
                        }
                        account.loaded(result);
                    }
                    Event::SavedDriveFolder(result) => match result {
                        Ok(folder) => {
                            if let Some(folder) = &folder {
                                drive_folder.set_subtitle(&folder.path);
                            }
                            documents.show_folder(folder, &requests);
                        }
                        Err(message) => {
                            drive_folder.set_subtitle(&message);
                            documents.show_folder(None, &requests);
                        }
                    },
                    Event::OpenGoogle(url) => {
                        if let Some(window) = weak_window.upgrade() {
                            account.open_browser(&window, &url);
                        }
                    }
                    Event::SignedIn(result) => {
                        if result.is_ok()
                            && sync.can_change_folders()
                            && !choose_drive.is_sensitive()
                        {
                            choose_drive.set_sensitive(true);
                        }
                        account.finished(result);
                    }
                    Event::SyncStatus(status) => {
                        documents.set_can_save(matches!(status, Ok(Status::Ready)));
                        sync.update(status, None);
                        sync.schedule(&requests);
                        if !sync.can_change_folders() {
                            choose.set_sensitive(false);
                            choose_drive.set_sensitive(false);
                        }
                    }
                    Event::SyncReview(review) => {
                        if let Some(window) = weak_window.upgrade() {
                            sync.review(&window, &requests, review);
                        }
                    }
                    Event::SyncStarted(pass) => {
                        choose.set_sensitive(false);
                        choose_drive.set_sensitive(false);
                        sync.started(pass);
                    }
                    Event::SyncProgress(progress) => sync.show_progress(progress),
                    Event::SyncFinished(pass, result, status) => {
                        documents.set_can_save(matches!(status, Ok(Status::Ready)));
                        sync.finished(pass, result, status);
                        sync.schedule(&requests);
                        if !sync.can_change_folders() {
                            choose.set_sensitive(false);
                            choose_drive.set_sensitive(false);
                        }
                    }
                    Event::Automatic(result) => {
                        sync.update_automatic(result);
                        sync.schedule(&requests);
                    }
                }
            }
        }
    ));
    window.connect_close_request(move |_| {
        closing_account.cancel();
        closing_sync.cancel_timer();
        closing_sync.cancel();
        closing_documents.cancel();
        if let Some(cancel) = browsing.borrow().as_ref() {
            cancel.request();
        }
        event_task.abort();
        glib::Propagation::Proceed
    });
    window.present();
    (requests, worker)
}
