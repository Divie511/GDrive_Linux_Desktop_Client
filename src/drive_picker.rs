use crate::Request;
use adw::prelude::*;
use drive_desktop::{
    google::picker::{Action, Page, Reply},
    rclone::Cancellation,
};
use gtk::{glib, pango};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::mpsc,
};

type Response = Result<Reply, String>;
pub(crate) type ReplySender = async_channel::Sender<Response>;

pub(crate) fn connect(
    button: &gtk::Button,
    window: &adw::ApplicationWindow,
    destination: &adw::ActionRow,
    requests: &mpsc::Sender<Request>,
) -> Rc<RefCell<Option<Cancellation>>> {
    let browsing = Rc::new(RefCell::new(None));
    button.connect_clicked(glib::clone!(
        #[weak]
        window,
        #[weak]
        destination,
        #[strong]
        browsing,
        #[strong]
        requests,
        move |_| {
            if browsing.borrow().is_none() {
                present(&window, &destination, requests.clone(), browsing.clone());
            }
        }
    ));
    browsing
}

struct Controls {
    requests: mpsc::Sender<Request>,
    reply: ReplySender,
    cancel: Cancellation,
    path: gtk::Label,
    status: gtk::Label,
    rows: gtk::ListBox,
    back: gtk::Button,
    refresh: gtk::Button,
    choose: gtk::Button,
    loaded: Cell<bool>,
    can_choose: Cell<bool>,
}

fn present(
    window: &adw::ApplicationWindow,
    destination: &adw::ActionRow,
    requests: mpsc::Sender<Request>,
    browsing: Rc<RefCell<Option<Cancellation>>>,
) {
    let dialog = adw::Dialog::builder()
        .title("Choose a Drive folder")
        .content_width(490)
        .content_height(500)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    dialog.set_child(Some(&toolbar));
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_start(18);
    content.set_margin_end(18);
    content.set_margin_top(12);
    content.set_margin_bottom(16);
    toolbar.set_content(Some(&content));

    let nav = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let back = gtk::Button::with_label("Back");
    let path = gtk::Label::new(Some("My Drive"));
    path.set_hexpand(true);
    path.set_xalign(0.0);
    path.set_ellipsize(pango::EllipsizeMode::Start);
    path.add_css_class("heading");
    let refresh = gtk::Button::with_label("Refresh");
    nav.append(&back);
    nav.append(&path);
    nav.append(&refresh);
    content.append(&nav);

    let rows = gtk::ListBox::new();
    rows.set_selection_mode(gtk::SelectionMode::None);
    rows.add_css_class("boxed-list");
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&rows)
        .build();
    content.append(&scroll);

    let status = gtk::Label::new(None);
    status.set_wrap(true);
    status.set_xalign(0.0);
    content.append(&status);
    let choose = gtk::Button::with_label("Choose this folder");
    choose.add_css_class("suggested-action");
    choose.set_halign(gtk::Align::End);
    content.append(&choose);

    let cancel = Cancellation::default();
    browsing.replace(Some(cancel.clone()));
    let (reply, receiver) = async_channel::unbounded();
    let controls = Rc::new(Controls {
        requests,
        reply,
        cancel: cancel.clone(),
        path,
        status,
        rows,
        back,
        refresh,
        choose,
        loaded: Cell::new(false),
        can_choose: Cell::new(false),
    });
    type PickerButton<'a> = (&'a gtk::Button, fn(&Controls) -> Action);
    let buttons: [PickerButton<'_>; 3] = [
        (&controls.back, |_| Action::Back),
        (&controls.refresh, |view| {
            if view.loaded.get() {
                Action::Refresh
            } else {
                Action::Open
            }
        }),
        (&controls.choose, |_| Action::Choose),
    ];
    for (button, action) in buttons {
        let weak = Rc::downgrade(&controls);
        button.connect_clicked(move |_| {
            if let Some(controls) = weak.upgrade() {
                controls.send(action(&controls));
            }
        });
    }
    controls.send(Action::Open);
    let weak_dialog = dialog.downgrade();
    let destination = destination.downgrade();
    let event_task = glib::spawn_future_local(async move {
        while let Ok(result) = receiver.recv().await {
            match result {
                Ok(Reply::Page(page)) => controls.render(page),
                Ok(Reply::Saved(path)) => {
                    if let Some(row) = destination.upgrade() {
                        row.set_subtitle(&path);
                    }
                    if let Some(dialog) = weak_dialog.upgrade() {
                        dialog.close();
                    }
                    break;
                }
                Err(message) => {
                    controls.status.set_label(&message);
                    controls.set_busy(false);
                }
            }
        }
    });
    dialog.connect_closed(move |_| {
        cancel.request();
        browsing.take();
        event_task.abort();
    });
    dialog.present(Some(window));
}

impl Controls {
    fn send(&self, action: Action) {
        self.status.set_label(if matches!(action, Action::Choose) {
            "Checking your folder choice…"
        } else {
            "Loading folders…"
        });
        self.set_busy(true);
        if self
            .requests
            .send(Request::BrowseDrive(
                action,
                self.cancel.clone(),
                self.reply.clone(),
            ))
            .is_err()
        {
            self.status
                .set_label("The Drive picker stopped. Reopen the app to try again.");
        }
    }

    fn set_busy(&self, busy: bool) {
        self.rows.set_sensitive(!busy);
        self.refresh.set_sensitive(!busy);
        self.back.set_sensitive(!busy && self.can_choose.get());
        self.choose.set_sensitive(!busy && self.can_choose.get());
    }

    fn render(self: &Rc<Self>, page: Page) {
        self.loaded.set(true);
        self.can_choose.set(page.can_choose);
        self.path.set_label(&page.path);
        self.path.set_tooltip_text(Some(&page.path));
        while let Some(row) = self.rows.first_child() {
            self.rows.remove(&row);
        }
        self.status.set_label(match (page.can_choose, page.folders.is_empty()) {
            (true, true) => "This folder has no subfolders. You can still choose it.",
            (false, true) => "My Drive has no folders to choose. Create a folder in Google Drive, then refresh.",
            (true, false) => "Choose this folder or open one of its subfolders.",
            (false, false) => "Open the folder you want to choose.",
        });
        for folder in page.folders {
            let row = adw::ActionRow::builder()
                .use_markup(false)
                .title(folder.label())
                .activatable(true)
                .build();
            row.add_prefix(&gtk::Image::from_icon_name("folder-symbolic"));
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            let weak = Rc::downgrade(self);
            row.connect_activated(move |_| {
                if let Some(controls) = weak.upgrade() {
                    controls.send(Action::Enter(folder.id.clone()));
                }
            });
            self.rows.append(&row);
        }
        self.set_busy(false);
    }
}
