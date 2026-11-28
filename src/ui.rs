mod application;
mod install_dialog;
pub mod install_model;
mod window;

pub use application::LooseleafApplication;
pub use install_dialog::LooseleafInstallDialog;
pub use window::LooseleafWindow;

const EMPTY_STACK_PAGE_NAME: &str = "empty";
const LIBRARY_STACK_PAGE_NAME: &str = "library";

/// High-level presentation state of the main library view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryViewState {
    /// No managed applications are installed; show the onboarding status page.
    Empty,
    /// At least one managed application exists; show the searchable library list.
    Populated,
}

impl LibraryViewState {
    /// Returns the `GtkStack` child name corresponding to this view state.
    #[must_use]
    pub const fn stack_page_name(self) -> &'static str {
        match self {
            Self::Empty => EMPTY_STACK_PAGE_NAME,
            Self::Populated => LIBRARY_STACK_PAGE_NAME,
        }
    }

    /// Reports whether search controls should be visible in the header bar.
    #[must_use]
    pub const fn shows_search_controls(self) -> bool {
        match self {
            Self::Empty => false,
            Self::Populated => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_state_hides_search_and_selects_empty_page() {
        let state = LibraryViewState::Empty;

        assert_eq!(state.stack_page_name(), "empty");
        assert!(!state.shows_search_controls());
    }

    #[test]
    fn populated_state_shows_search_and_selects_library_page() {
        let state = LibraryViewState::Populated;

        assert_eq!(state.stack_page_name(), "library");
        assert!(state.shows_search_controls());
    }
}
