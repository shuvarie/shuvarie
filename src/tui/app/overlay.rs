//! The overlay registry: the [`Overlay`] enum and the dispatches keyed on it.
//!
//! Every overlay the app can show is one entry in [`overlay_registry!`], and
//! that one list generates the enum plus the three passes that depend on it:
//! a key press (`App::route_overlay_key`), a bracketed paste
//! (`App::route_overlay_paste`), and the close pass that clears the models
//! (`App::close_overlay_models`). Because the enum and the matches come from
//! the same list, an overlay cannot be added to one and forgotten in the
//! other.
//!
//! Two passes still live beside the models they serve, in `app.rs`:
//! `App::view_session_page` (paint order, bottom to top — each popup's `view`
//! returns early when it is closed) and `App::set_viewport` (each scrollable
//! popup's list height, computed by the popup's own module).

use super::*;

/// Declares the `Overlay` enum and every dispatch keyed on it, from one table.
///
/// Each entry is
///
/// ```text
/// Variant: model_field [(option | keep)] => AppMessageVariant
///          [, key: |msg| ...]
///          [, paste: |text| ...];
/// ```
///
/// - `model_field` is the `App` field holding the overlay's model.
/// - `(option)` marks the two forms that exist only while their dialog is open
///   (`Option<T>`): they route and paint only when present, and the close pass
///   drops them.
/// - `(keep)` marks a model that `App::close_overlay` leaves open — onboarding
///   and the screensaver outlive the dialogs opened over them, and the close
///   pass re-asserts their page.
/// - `AppMessageVariant` is the `AppMessage` variant the model's messages ride
///   in.
/// - `key:` overrides how the model's message becomes an `AppMessage` — the
///   quit prompt maps its two messages to two unit variants.
/// - `paste:` supplies the message a bracketed paste produces; an entry
///   without it drops pastes.
macro_rules! overlay_registry {
    (
        $(
            $(#[$doc:meta])*
            $variant:ident : $model:ident $( ( $kind:ident ) )? => $message:ident
                $( , key: $key:expr )?
                $( , paste: $paste:expr )?
            ;
        )*
    ) => {
        /// Which dialog currently owns the keyboard: every overlay is a modal
        /// dialog, the onboarding flow, or the screensaver, and it routes key
        /// presses, pastes, and its close as one unit.
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub enum Overlay {
            /// No overlay: the session screen owns the keyboard.
            None,
            $( $(#[$doc])* $variant, )*
        }

        impl App {
            /// Routes a key press to the overlay that owns the keyboard;
            /// `None` when no overlay is open, so the session gets the key.
            pub(super) fn route_overlay_key(&self, key: &KeyEvent) -> Option<AppMessage> {
                match self.overlay {
                    Overlay::None => None,
                    $(
                        Overlay::$variant => overlay_registry!(
                            @key self, $model $( ( $kind ) )?, $message, key $( , $key )? ;
                        ),
                    )*
                }
            }

            /// Routes a bracketed paste to the overlay that accepts one (a
            /// search row or a text field); a navigation-only dialog drops it.
            pub(super) fn route_overlay_paste(&self, text: &str) -> Option<AppMessage> {
                match self.overlay {
                    Overlay::None => self.session.map_paste(text).map(AppMessage::Session),
                    $(
                        Overlay::$variant => overlay_registry!(
                            @paste self, $model $( ( $kind ) )?, text $( , $paste )? ;
                        ),
                    )*
                }
            }

            /// Closes the overlay models a reset drops (`App::close_overlay`).
            /// A `keep` entry is left open: onboarding and the screensaver
            /// outlive the dialogs opened over them, and `close_overlay`
            /// re-asserts their page.
            pub(super) fn close_overlay_models(&mut self) {
                $(
                    overlay_registry!(@close self, $model $( ( $kind ) )? ;);
                )*
            }
        }
    };

    // ---- key routing ------------------------------------------------------
    // One overlay's key routing: a stored model, an optional form (`option`),
    // a model that outlives a close (`keep`, routed like a stored one), or a
    // model whose message needs mapping before it becomes an `AppMessage`.
    // `$k` is the generated function's `key` parameter, passed in so the
    // identifier resolves across the nested expansion.
    (@key $self:ident, $model:ident ( option ), $message:ident, $k:ident ;) => {
        $self
            .$model
            .as_ref()
            .and_then(|model| model.map_event($k))
            .map(AppMessage::$message)
    };
    (@key $self:ident, $model:ident ( option ), $message:ident, $k:ident, $map:expr ;) => {
        $self
            .$model
            .as_ref()
            .and_then(|model| model.map_event($k))
            .map($map)
    };
    (@key $self:ident, $model:ident ( keep ), $message:ident, $k:ident ;) => {
        $self.$model.map_event($k).map(AppMessage::$message)
    };
    (@key $self:ident, $model:ident ( keep ), $message:ident, $k:ident, $map:expr ;) => {
        $self.$model.map_event($k).map($map)
    };
    (@key $self:ident, $model:ident, $message:ident, $k:ident ;) => {
        $self.$model.map_event($k).map(AppMessage::$message)
    };
    (@key $self:ident, $model:ident, $message:ident, $k:ident, $map:expr ;) => {
        $self.$model.map_event($k).map($map)
    };

    // ---- paste routing ----------------------------------------------------
    // An entry without a `paste:` clause drops the paste; an optional form
    // drops it too when the form is absent.
    (@paste $self:ident, $model:ident ( option ), $t:ident ;) => { None };
    (@paste $self:ident, $model:ident ( option ), $t:ident, $paste:expr ;) => {
        $self.$model.as_ref().map(|_| ($paste)($t))
    };
    (@paste $self:ident, $model:ident ( keep ), $t:ident ;) => { None };
    (@paste $self:ident, $model:ident ( keep ), $t:ident, $paste:expr ;) => {
        Some(($paste)($t))
    };
    (@paste $self:ident, $model:ident, $t:ident ;) => { None };
    (@paste $self:ident, $model:ident, $t:ident, $paste:expr ;) => {
        Some(($paste)($t))
    };

    // ---- close pass -------------------------------------------------------
    // A `keep` model is left open: onboarding and the screensaver outlive the
    // dialogs opened over them, and `close_overlay` re-asserts their page.
    (@close $self:ident, $model:ident ( keep ) ;) => {};
    (@close $self:ident, $model:ident ( option ) ;) => { $self.$model = None; };
    (@close $self:ident, $model:ident ;) => { $self.$model.close(); };
}

overlay_registry! {
    /// The onboarding flow: the full screen while no provider is configured.
    /// It outlives the dialogs opened over it (`keep`).
    Welcome: welcome (keep) => Welcome;

    /// The add/edit-provider form. Its fields are plain strings, so the form
    /// exists only while the dialog is open.
    AddProvider: add_provider_form (option) => AddProvider,
        paste: |text: &str| {
            AppMessage::AddProvider(AddProviderMessage::Paste(text.to_string()))
        };

    /// Register or edit a decision-model connection. A decision model is not a
    /// generative LLM, so it has no Selene catalog entry, no transport list,
    /// and no OAuth — just one System One endpoint and a free-text model name.
    AddDecisionProvider: add_decision_provider_form (option) => AddDecisionProvider,
        paste: |text: &str| {
            AppMessage::AddDecisionProvider(AddDecisionProviderMessage::Paste(text.to_string()))
        };

    /// The `/attach` picker: a centred fuzzy finder over one directory, whose
    /// pick lands in the composer's pending attachment strip.
    Attach: attach => Attach,
        paste: |text: &str| AppMessage::Attach(AttachMessage::Paste(text.to_string()));

    /// The `/attach` picker's directory prompt (Ctrl+D): one line naming the
    /// directory to search next.
    AttachDir: attach_dir => AttachDir,
        paste: |text: &str| AppMessage::AttachDir(DirPromptMessage::Paste(text.to_string()));

    /// The `/manage-attachments` dialog: the composer's pending attachments,
    /// added to, reordered, and removed from in one place.
    ManageAttachments: manage_attachments => ManageAttachments;

    ModelPicker: model_picker => ModelPicker,
        paste: |text: &str| {
            AppMessage::ModelPicker(ModelPickerMessage::Search(SearchMessage::Paste(
                text.to_string(),
            )))
        };

    CommandMenu: command_menu => CommandMenu,
        paste: |text: &str| {
            AppMessage::CommandMenu(CommandMenuMessage::Search(SearchMessage::Paste(
                text.to_string(),
            )))
        };

    /// The quit prompt: its two messages are the two unit `AppMessage`
    /// variants, so it maps them itself.
    ConfirmQuit: confirm_quit => ConfirmQuit,
        key: |m| match m {
            ConfirmQuitMessage::Confirm => AppMessage::ConfirmQuit,
            ConfirmQuitMessage::Cancel => AppMessage::CancelQuit,
        };

    /// The `/scan-providers` confirmation dialog: the providers whose key
    /// variables the environment holds, offered as one batch to register.
    ProviderScan: provider_scan => ProviderScan;

    /// The "sync from…" picker (Ctrl+O): which copy of a registry to sync,
    /// opened over the provider or model selector.
    SyncFrom: sync_from => SyncFrom;

    SessionPicker: session_picker => SessionPicker,
        paste: |text: &str| {
            AppMessage::SessionPicker(SessionPickerMessage::Search(SearchMessage::Paste(
                text.to_string(),
            )))
        };

    HistorySearch: history_search => HistorySearch,
        paste: |text: &str| {
            AppMessage::HistorySearch(HistorySearchMessage::Paste(text.to_string()))
        };

    /// The session-title editor opened by a click on the title row.
    TitleEdit: title_popup => TitlePopup,
        paste: |text: &str| AppMessage::TitlePopup(TitleMessage::Paste(text.to_string()));

    /// The message-tree popup: rewind, fork, or delete a branch.
    Tree: tree_popup => Tree;

    Scene: scene_picker => Scene;

    Variant: variant_picker => Variant;

    ThemePicker: theme_picker => Theme;

    Codemode: codemode_editor => Codemode;

    /// The `/settings` overlay: staged edits for the global and local config
    /// layers, saved with Ctrl+S.
    Settings: settings_editor => Settings;

    AssistedBy: assisted_by => AssistedBy;

    MediaViewer: media_view => MediaViewer;

    /// The `/screensaver` scene: the welcome art fullscreen over a live
    /// session, dismissed by a key press. It outlives a dialog opened over it
    /// (`keep`).
    Screensaver: screensaver (keep) => Screensaver;

    Todos: todo_popup => Todos;

    /// The `/goal` dialog: the conversation's goals, active one first in view.
    Goal: goal_popup => Goal;

    /// The `/peak-table` popup: the active model's peak/off-peak windows (only
    /// reachable while the catalog declares a schedule).
    PeakTable: peak_table => PeakTable;
}
