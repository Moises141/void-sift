//! Decides what each WebView2 profile should be doing with each extension.
//!
//! WebView2 runs the extensions itself: it applies their site rules, isolates
//! their scripts from the page and gives them the `chrome.*` APIs. Sift never
//! injects extension code; it only keeps each profile in step with Settings.
//!
//! This file is deliberately free of dependencies so the rules are easy to test.

/// Action popups are the extension's toolbar UI. Options pages stay full tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionPage {
    ActionPopup,
    Options,
}

impl ExtensionPage {
    pub fn from_request(page: &str) -> Self {
        if page == "options" {
            Self::Options
        } else {
            Self::ActionPopup
        }
    }
}

/// What the user wants for one extension.
#[derive(Debug, Clone)]
pub struct Wanted {
    pub item_id: String,
    /// WebView2's ID for the extension. Empty until it has been added once.
    pub native_id: String,
    pub dir_path: String,
    pub enabled: bool,
    pub allow_private: bool,
    pub removed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Add { item_id: String, dir_path: String },
    SetEnabled { native_id: String, enabled: bool },
    Remove { native_id: String },
}

/// Compares Settings with what a profile has (`(native_id, enabled)` pairs).
/// Extensions Sift does not know about, such as WebView2's own, are left alone.
pub fn plan(wanted: &[Wanted], installed: &[(String, bool)], private: bool) -> Vec<Action> {
    let mut actions = Vec::new();
    for w in wanted {
        let found = installed
            .iter()
            .find(|(id, _)| !w.native_id.is_empty() && *id == w.native_id);
        if w.removed {
            // A reinstall can reuse the ID of an old removal record.
            let reinstalled = wanted
                .iter()
                .any(|o| !o.removed && o.native_id == w.native_id);
            if found.is_some() && !reinstalled {
                actions.push(Action::Remove { native_id: w.native_id.clone() });
            }
            continue;
        }
        let on = w.enabled && (!private || w.allow_private);
        match found {
            Some((_, is_on)) if *is_on != on => actions.push(Action::SetEnabled {
                native_id: w.native_id.clone(),
                enabled: on,
            }),
            None if on && !w.dir_path.is_empty() => actions.push(Action::Add {
                item_id: w.item_id.clone(),
                dir_path: w.dir_path.clone(),
            }),
            _ => {}
        }
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ext(native_id: &str) -> Wanted {
        Wanted {
            item_id: "item".into(),
            native_id: native_id.into(),
            dir_path: "dir".into(),
            enabled: true,
            allow_private: false,
            removed: false,
        }
    }

    fn has(on: bool) -> Vec<(String, bool)> {
        vec![("abc".into(), on)]
    }

    #[test]
    fn adds_only_what_is_missing_and_wanted() {
        assert!(matches!(plan(&[ext("")], &[], false)[..], [Action::Add { .. }]));
        assert!(plan(&[ext("abc")], &has(true), false).is_empty());
        let off = Wanted { enabled: false, ..ext("abc") };
        assert!(plan(&[off], &[], false).is_empty());
    }

    #[test]
    fn private_profile_only_gets_allowed_extensions() {
        assert!(plan(&[ext("abc")], &[], true).is_empty());
        assert_eq!(
            plan(&[ext("abc")], &has(true), true),
            vec![Action::SetEnabled { native_id: "abc".into(), enabled: false }]
        );
        let allowed = Wanted { allow_private: true, ..ext("abc") };
        assert!(matches!(plan(&[allowed], &[], true)[..], [Action::Add { .. }]));
    }

    #[test]
    fn removal_reaches_profiles_later_but_spares_reinstalls() {
        let gone = Wanted { removed: true, ..ext("abc") };
        assert_eq!(
            plan(std::slice::from_ref(&gone), &has(true), false),
            vec![Action::Remove { native_id: "abc".into() }]
        );
        assert!(plan(&[gone, ext("abc")], &has(true), false).is_empty());
    }

    #[test]
    fn unknown_extensions_are_left_alone() {
        assert!(plan(&[], &has(true), false).is_empty());
    }

    #[test]
    fn options_pages_are_not_action_popups() {
        assert_eq!(ExtensionPage::from_request("popup"), ExtensionPage::ActionPopup);
        assert_eq!(ExtensionPage::from_request("options"), ExtensionPage::Options);
    }
}
