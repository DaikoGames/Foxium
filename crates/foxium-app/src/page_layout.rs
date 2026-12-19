//! A layout manager that reports the page rectangle without polling.
//!
//! GTK 4 removed `size-allocate`. A tick callback or a timer would be a polling
//! workaround for a frame notification, which this milestone forbids. Instead
//! `page_host` gets its own layout manager: GTK calls `allocate` on every layout
//! change, and this manager calls the window back **only** when the size really
//! changed. The window then sends one `set_viewport` frame.
//!
//! The manager also lays out the child of `page_host`: the single content box
//! fills the page area, and that box centres the idle card or the crash panel
//! the same way the G1 box did.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::subclass::prelude::*;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct PageLayout {
        pub last: Cell<(i32, i32)>,
        pub callback: RefCell<Option<Rc<dyn Fn(i32, i32)>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PageLayout {
        const NAME: &'static str = "FoxiumPageLayout";
        type Type = super::PageLayout;
        type ParentType = gtk4::LayoutManager;
    }

    impl ObjectImpl for PageLayout {}

    impl LayoutManagerImpl for PageLayout {
        fn measure(
            &self,
            _widget: &gtk4::Widget,
            _orientation: gtk4::Orientation,
            _for_size: i32,
        ) -> (i32, i32, i32, i32) {
            // No minimum: the page area follows the window, and the child is
            // allocated whatever this widget gets.
            (0, 0, -1, -1)
        }

        fn allocate(&self, widget: &gtk4::Widget, width: i32, height: i32, _baseline: i32) {
            if self.last.get() != (width, height) {
                self.last.set((width, height));
                if let Some(callback) = self.callback.borrow().as_ref() {
                    callback(width, height);
                }
            }

            let mut child = widget.first_child();
            while let Some(current) = child {
                child = current.next_sibling();
                if current.is_visible() {
                    current.allocate(width, height, -1, None);
                }
            }
        }
    }
}

glib::wrapper! {
    /// The layout manager of the page area.
    pub struct PageLayout(ObjectSubclass<imp::PageLayout>) @extends gtk4::LayoutManager;
}

impl Default for PageLayout {
    fn default() -> Self {
        Self::new()
    }
}

impl PageLayout {
    pub fn new() -> Self {
        glib::Object::new()
    }

    /// Installs the size callback. It runs during the layout pass, so it must
    /// not start a second layout; the window defers its work to an idle.
    pub fn set_callback(&self, callback: impl Fn(i32, i32) + 'static) {
        *self.imp().callback.borrow_mut() = Some(Rc::new(callback));
    }

    /// The last size that was announced.
    pub fn last_size(&self) -> (i32, i32) {
        self.imp().last.get()
    }
}
