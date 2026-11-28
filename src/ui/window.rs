use gtk4::{gio, glib, prelude::*, subclass::prelude::*};
use libadwaita as adw;

use crate::ui::LibraryViewState;

mod imp {
    use adw::subclass::prelude::*;
    use gtk4::CompositeTemplate;
    use gtk4::{glib, prelude::*, subclass::prelude::*};
    use libadwaita as adw;

    use crate::ui::LibraryViewState;

    #[derive(Debug, Default, CompositeTemplate)]
    #[template(resource = "/io/github/rburmorrison/Looseleaf/ui/window.ui")]
    pub struct LooseleafWindow {
        #[template_child]
        pub split_view: TemplateChild<adw::OverlaySplitView>,
        #[template_child]
        pub search_button: TemplateChild<gtk4::ToggleButton>,
        #[template_child]
        pub search_bar: TemplateChild<gtk4::SearchBar>,
        #[template_child]
        pub content_stack: TemplateChild<gtk4::Stack>,
        #[template_child]
        pub empty_install_button: TemplateChild<gtk4::MenuButton>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for LooseleafWindow {
        const NAME: &'static str = "LooseleafWindow";
        type Type = super::LooseleafWindow;
        type ParentType = adw::ApplicationWindow;

        fn class_init(klass: &mut Self::Class) {
            klass.bind_template();
        }

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for LooseleafWindow {
        fn constructed(&self) {
            self.parent_constructed();

            self.search_button
                .bind_property("active", &*self.search_bar, "search-mode-enabled")
                .bidirectional()
                .sync_create()
                .build();

            let window = self.obj();
            window.register_placeholder_actions();
            window.apply_view_state(LibraryViewState::Empty);
        }
    }

    impl WidgetImpl for LooseleafWindow {}
    impl WindowImpl for LooseleafWindow {}
    impl ApplicationWindowImpl for LooseleafWindow {}
    impl AdwApplicationWindowImpl for LooseleafWindow {}
}

glib::wrapper! {
    /// Primary Looseleaf window backed by the `window.ui` composite template.
    pub struct LooseleafWindow(ObjectSubclass<imp::LooseleafWindow>)
        @extends adw::ApplicationWindow, gtk4::ApplicationWindow, gtk4::Window, gtk4::Widget,
        @implements gio::ActionGroup, gio::ActionMap, gtk4::Accessible, gtk4::Buildable,
                    gtk4::ConstraintTarget, gtk4::Native, gtk4::Root, gtk4::ShortcutManager;
}

impl LooseleafWindow {
    /// Creates a new Looseleaf main window attached to `application`.
    #[must_use]
    pub fn new(application: &adw::Application) -> Self {
        glib::Object::builder()
            .property("application", application)
            .build()
    }

    /// Updates visible chrome and stack page for the given library state.
    pub fn apply_view_state(&self, view_state: LibraryViewState) {
        let imp = self.imp();

        imp.content_stack
            .set_visible_child_name(view_state.stack_page_name());
        imp.search_button
            .set_visible(view_state.shows_search_controls());

        if !view_state.shows_search_controls() {
            imp.search_bar.set_search_mode(false);
        }
    }

    fn register_placeholder_actions(&self) {
        // Keep menu items visually enabled while backend handlers are unimplemented.
        let install_file = gio::ActionEntry::builder("install-file")
            .activate(|_, _, _| {})
            .build();
        let install_folder = gio::ActionEntry::builder("install-folder")
            .activate(|_, _, _| {})
            .build();

        self.add_action_entries([install_file, install_folder]);
    }
}
