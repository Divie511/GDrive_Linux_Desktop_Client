use crate::Request;
use adw::prelude::*;
use drive_desktop::{
    google::online::{FolderLink, Preview},
    rclone::Cancellation,
};
use gtk::glib;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::mpsc,
};

pub(crate) type ReplySender = async_channel::Sender<Result<Preview, String>>;

#[derive(Clone)]
pub(crate) struct Controls(Rc<Widgets>);

struct Widgets {
    group: adw::PreferencesGroup,
    folder: gtk::LinkButton,
    refresh: gtk::Button,
    status: adw::ActionRow,
    rows: RefCell<Vec<(adw::ActionRow, gtk::Button)>>,
    pending: RefCell<Option<Cancellation>>,
    can_save: Cell<bool>,
}

impl Controls {
    pub(crate) fn new() -> Self {
        let group = adw::PreferencesGroup::new();
        group.set_title("Online documents");
        group.set_visible(false);

        let folder_row = adw::ActionRow::builder()
            .title("View all files and subfolders")
            .build();
        let folder = gtk::LinkButton::with_label("https://drive.google.com/", "Open Drive folder");
        folder.set_valign(gtk::Align::Center);
        folder_row.add_suffix(&folder);
        group.add(&folder_row);

        let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
        refresh.set_tooltip_text(Some("Refresh online documents"));
        refresh.update_property(&[gtk::accessible::Property::Label("Refresh online documents")]);
        group.set_header_suffix(Some(&refresh));
        let status = adw::ActionRow::builder().use_markup(false).build();
        status.set_title_lines(2);
        group.add(&status);

        Self(Rc::new(Widgets {
            group,
            folder,
            refresh,
            status,
            rows: RefCell::default(),
            pending: RefCell::default(),
            can_save: Cell::new(false),
        }))
    }

    pub(crate) fn group(&self) -> &adw::PreferencesGroup {
        &self.0.group
    }

    pub(crate) fn connect(&self, requests: &mpsc::Sender<Request>) {
        let weak = Rc::downgrade(&self.0);
        let requests = requests.clone();
        self.0.refresh.connect_clicked(move |_| {
            if let Some(widgets) = weak.upgrade() {
                Controls(widgets).load(&requests);
            }
        });
    }

    pub(crate) fn show_folder(&self, folder: Option<FolderLink>, requests: &mpsc::Sender<Request>) {
        self.cancel();
        self.clear_rows();
        if let Some(folder) = folder {
            self.0.folder.set_uri(&folder.url);
            self.0.group.set_visible(true);
            self.load(requests);
        } else {
            self.0.group.set_visible(false);
        }
    }

    pub(crate) fn cancel(&self) {
        if let Some(pending) = self.0.pending.take() {
            pending.request();
        }
    }

    pub(crate) fn set_can_save(&self, ready: bool) {
        self.0.can_save.set(ready);
        for (_, button) in self.0.rows.borrow().iter() {
            update_save_button(button, ready);
        }
    }

    fn load(&self, requests: &mpsc::Sender<Request>) {
        self.cancel();
        let cancel = Cancellation::default();
        let (reply, receiver) = async_channel::bounded(1);
        if requests
            .send(Request::ListOnlineDocuments(cancel.clone(), reply))
            .is_err()
        {
            self.show_message(Some(
                "Could not load links. Open the Drive folder to find your documents.",
            ));
            return;
        }
        self.0.pending.replace(Some(cancel.clone()));
        self.0.refresh.set_sensitive(false);
        self.show_message(Some("Loading document links…"));
        let weak = Rc::downgrade(&self.0);
        let requests = requests.clone();
        glib::spawn_future_local(async move {
            let result = receiver.recv().await;
            if cancel.requested() {
                return;
            }
            if let Some(widgets) = weak.upgrade() {
                let controls = Controls(widgets);
                controls.0.pending.take();
                controls.0.refresh.set_sensitive(true);
                match result {
                    Ok(Ok(preview)) => controls.render(preview, &requests),
                    _ => controls.show_message(Some(
                        "Could not load links. Open the Drive folder to find your documents.",
                    )),
                }
            }
        });
    }

    fn render(&self, preview: Preview, requests: &mpsc::Sender<Request>) {
        self.clear_rows();
        self.show_message(match (preview.documents.is_empty(), preview.has_more) {
            (_, true) => Some("Open the Drive folder to see all documents."),
            (true, false) => Some("No Google Docs, Sheets or Slides directly in this folder."),
            (false, false) => None,
        });
        for document in preview.documents {
            let row = adw::ActionRow::builder()
                .title(&document.name)
                .subtitle(document.kind)
                .use_markup(false)
                .build();
            row.set_title_lines(2);
            let link = gtk::LinkButton::with_label(&document.url, "Open in browser");
            link.set_valign(gtk::Align::Center);
            link.update_property(&[gtk::accessible::Property::Label(&format!(
                "Open {} in browser",
                document.name
            ))]);
            row.add_suffix(&link);
            let save = gtk::Button::with_label("Save shortcut");
            save.set_valign(gtk::Align::Center);
            save.update_property(&[gtk::accessible::Property::Label(&format!(
                "Save a local shortcut for {}",
                document.name
            ))]);
            update_save_button(&save, self.0.can_save.get());
            let widgets = Rc::downgrade(&self.0);
            save.connect_clicked(glib::clone!(
                #[weak]
                row,
                #[strong]
                requests,
                move |button| {
                    let (reply, receiver) = async_channel::bounded(1);
                    if requests
                        .send(Request::SaveShortcut(document.clone(), reply))
                        .is_err()
                    {
                        row.set_subtitle(
                            "Could not save the shortcut. Reopen the app to try again.",
                        );
                        return;
                    }
                    row.set_subtitle("Saving shortcut…");
                    button.set_sensitive(false);
                    glib::spawn_future_local(glib::clone!(
                        #[weak]
                        row,
                        #[weak]
                        button,
                        #[strong]
                        widgets,
                        async move {
                            match receiver.recv().await {
                                Ok(Ok(())) => {
                                    row.set_subtitle("Shortcut saved in the local folder.")
                                }
                                Ok(Err(message)) => row.set_subtitle(&message),
                                Err(_) => {
                                    row.set_subtitle("Could not save the shortcut. Try again.")
                                }
                            }
                            if let Some(widgets) = widgets.upgrade() {
                                update_save_button(&button, widgets.can_save.get());
                            }
                        }
                    ));
                }
            ));
            row.add_suffix(&save);
            self.0.group.add(&row);
            self.0.rows.borrow_mut().push((row, save));
        }
    }

    fn clear_rows(&self) {
        for (row, _) in self.0.rows.borrow_mut().drain(..) {
            self.0.group.remove(&row);
        }
    }

    fn show_message(&self, message: Option<&str>) {
        self.0.status.set_visible(message.is_some());
        if let Some(message) = message {
            self.0.status.set_title(message);
        }
    }
}

fn update_save_button(button: &gtk::Button, ready: bool) {
    button.set_sensitive(ready);
    button.set_tooltip_text(Some(if ready {
        "Save a browser shortcut in the local folder"
    } else {
        "Complete the first sync to save a shortcut"
    }));
}
