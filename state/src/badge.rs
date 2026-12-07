use crate::run::RunId;
use slotmap::{SecondaryMap, SlotMap, new_key_type};
use std::time::Instant;

new_key_type! {
    pub struct BadgeId;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Anchor {
    TopLeft,
    TopCenter,
    TopRight,
    MidLeft,
    MidRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

impl Anchor {
    pub const ALL: [Anchor; 8] = [
        Anchor::TopLeft,
        Anchor::TopCenter,
        Anchor::TopRight,
        Anchor::MidLeft,
        Anchor::MidRight,
        Anchor::BottomLeft,
        Anchor::BottomCenter,
        Anchor::BottomRight,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeState {
    Active,
    Complete,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeSource {
    Run(RunId),
    /// Notification attached to a diff or a review walk. At most one
    /// Review-sourced badge exists per workspace.
    Review,
    /// Status of the owned Claude subshell, re-derived each frame from the
    /// workspace's [`AgentStatus`](crate::agent_status::AgentStatus). At most
    /// one Agent-sourced badge exists per workspace.
    Agent,
    /// The marked call-graph trail, re-derived each frame from the
    /// workspace's [`TrailState`](crate::code_index::nav::TrailState). At most
    /// one Trail-sourced badge exists per workspace, and none once the trail
    /// is cleared.
    Trail,
    /// The walkthrough being played, re-derived each frame from the
    /// workspace's [`WalkthroughRun`](crate::walkthrough::run::WalkthroughRun).
    /// At most one Walkthrough-sourced badge exists per workspace, and none
    /// once the tour ends.
    Walkthrough,
    /// The focused editor's held chord, re-derived each frame from
    /// [`EditorState::pinned`](crate::editor_state::EditorState::pinned) and
    /// the `*_pin` mode names. At most one exists per workspace, and none while
    /// no mode is pinned.
    PinnedMode,
    /// One-shot version notice raised by `ShowVersion`, living in the
    /// app-level tray until the next key press dismisses it.
    Version,
    /// A keymap binding whose action name the registry does not know, so the
    /// key does nothing when pressed. At most one such badge exists app-wide,
    /// and it stands until a config reload finds the binding repaired.
    ConfigActions,
    /// A large file reading on the blocking pool before it opens. Dropped once
    /// every pending open installs.
    FileOpen,
    /// A `--continue` session restore replaying its buffers on the blocking
    /// pool. Dropped once the restore installs or is abandoned.
    SessionRestore,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Badge {
    pub source: BadgeSource,
    pub anchor: Anchor,
    pub state: BadgeState,
    pub label: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackDirection {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone)]
pub struct Tray {
    pub stack: StackDirection,
    pub max_visible: u8,
}

pub struct BadgeTray {
    badges: SlotMap<BadgeId, Badge>,
    trays: [Tray; 8],
    /// When each notice badge retires, keyed by the badge, so a badge that
    /// takes a retired one's place carries no deadline of its own.
    deadlines: SecondaryMap<BadgeId, Instant>,
}

impl BadgeTray {
    pub fn new() -> Self {
        let trays = Anchor::ALL.map(|anchor| {
            let stack = match anchor {
                Anchor::TopCenter | Anchor::BottomCenter => StackDirection::Horizontal,
                _ => StackDirection::Vertical,
            };
            Tray {
                stack,
                max_visible: 3,
            }
        });
        Self {
            badges: SlotMap::with_key(),
            trays,
            deadlines: SecondaryMap::new(),
        }
    }

    /// Raise `badge` in the tray of its anchor.
    ///
    /// An error badge logs one `warn` line on `stoat::status`. A caller that
    /// derives its badge again on each frame inserts it only when it changes,
    /// or the line repeats on each frame.
    pub fn insert(&mut self, badge: Badge) -> BadgeId {
        if badge.state == BadgeState::Error {
            tracing::warn!(
                target: "stoat::status",
                label = %badge.label,
                detail = ?badge.detail,
                "error badge shown"
            );
        }

        self.badges.insert(badge)
    }

    /// Raise `badge`, which [`Self::retire_expired`] takes down once the
    /// clock reaches `deadline`.
    pub fn insert_until(&mut self, badge: Badge, deadline: Instant) -> BadgeId {
        let id = self.insert(badge);
        self.deadlines.insert(id, deadline);
        id
    }

    pub(crate) fn remove(&mut self, id: BadgeId) -> Option<Badge> {
        self.deadlines.remove(id);
        self.badges.remove(id)
    }

    /// Take down every badge whose deadline `now` has reached, answering
    /// whether any went.
    pub fn retire_expired(&mut self, now: Instant) -> bool {
        let expired: Vec<BadgeId> = self
            .deadlines
            .iter()
            .filter(|&(_, &deadline)| deadline <= now)
            .map(|(id, _)| id)
            .collect();
        for &id in &expired {
            self.remove(id);
        }
        !expired.is_empty()
    }

    pub fn get(&self, id: BadgeId) -> Option<&Badge> {
        self.badges.get(id)
    }

    #[cfg(test)]
    pub(crate) fn get_mut(&mut self, id: BadgeId) -> Option<&mut Badge> {
        self.badges.get_mut(id)
    }

    pub fn at_anchor(&self, anchor: Anchor) -> impl Iterator<Item = (BadgeId, &Badge)> {
        self.badges.iter().filter(move |(_, b)| b.anchor == anchor)
    }

    pub fn tray(&self, anchor: Anchor) -> &Tray {
        &self.trays[anchor as usize]
    }

    pub fn find_by_source(&self, source: BadgeSource) -> Option<BadgeId> {
        self.badges
            .iter()
            .find(|(_, b)| b.source == source)
            .map(|(id, _)| id)
    }

    pub fn remove_by_source(&mut self, source: BadgeSource) -> Option<Badge> {
        if let Some(id) = self.find_by_source(source) {
            self.remove(id)
        } else {
            None
        }
    }

    pub fn is_empty(&self) -> bool {
        self.badges.is_empty()
    }
}

impl Default for BadgeTray {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn test_run_id() -> RunId {
        let mut map: SlotMap<RunId, ()> = SlotMap::with_key();
        map.insert(())
    }

    fn make_badge(anchor: Anchor, state: BadgeState, label: &str) -> Badge {
        Badge {
            source: BadgeSource::Run(test_run_id()),
            anchor,
            state,
            label: label.into(),
            detail: None,
        }
    }

    #[test]
    fn insert_and_query() {
        let mut tray = BadgeTray::new();
        assert!(tray.is_empty());

        let id = tray.insert(make_badge(Anchor::BottomRight, BadgeState::Active, "make"));
        assert!(!tray.is_empty());
        assert_eq!(tray.get(id).unwrap().anchor, Anchor::BottomRight);
        assert_eq!(tray.get(id).unwrap().label, "make");
    }

    #[test]
    fn at_anchor_filters() {
        let mut tray = BadgeTray::new();

        tray.insert(make_badge(Anchor::TopLeft, BadgeState::Active, "a"));
        tray.insert(make_badge(Anchor::BottomRight, BadgeState::Complete, "b"));
        tray.insert(make_badge(Anchor::TopLeft, BadgeState::Error, "c"));

        let top_left: Vec<_> = tray.at_anchor(Anchor::TopLeft).collect();
        assert_eq!(top_left.len(), 2);

        let bottom_right: Vec<_> = tray.at_anchor(Anchor::BottomRight).collect();
        assert_eq!(bottom_right.len(), 1);

        let empty: Vec<_> = tray.at_anchor(Anchor::MidLeft).collect();
        assert_eq!(empty.len(), 0);
    }

    #[test]
    fn remove_badge() {
        let mut tray = BadgeTray::new();
        let id = tray.insert(make_badge(Anchor::MidRight, BadgeState::Active, "x"));

        assert!(tray.remove(id).is_some());
        assert!(tray.is_empty());
        assert!(tray.get(id).is_none());
    }

    #[test]
    fn mutate_badge() {
        let mut tray = BadgeTray::new();
        let id = tray.insert(make_badge(Anchor::TopCenter, BadgeState::Active, "mk"));

        tray.get_mut(id).unwrap().state = BadgeState::Complete;
        assert_eq!(tray.get(id).unwrap().state, BadgeState::Complete);
    }

    #[test]
    fn default_tray_config() {
        let tray = BadgeTray::new();
        assert_eq!(tray.tray(Anchor::TopLeft).stack, StackDirection::Vertical);
        assert_eq!(
            tray.tray(Anchor::BottomRight).stack,
            StackDirection::Vertical
        );
        assert_eq!(tray.tray(Anchor::MidRight).stack, StackDirection::Vertical);
        assert_eq!(
            tray.tray(Anchor::TopCenter).stack,
            StackDirection::Horizontal
        );
        assert_eq!(
            tray.tray(Anchor::BottomCenter).stack,
            StackDirection::Horizontal
        );
        for anchor in Anchor::ALL {
            assert_eq!(tray.tray(anchor).max_visible, 3);
        }
    }

    #[test]
    fn a_badge_with_a_deadline_retires_once_the_clock_reaches_it() {
        let now = Instant::now();
        let at = |secs| now + Duration::from_secs(secs);
        let labels = |tray: &BadgeTray| -> Vec<String> {
            tray.at_anchor(Anchor::BottomRight)
                .map(|(_, badge)| badge.label.clone())
                .collect()
        };
        let mut tray = BadgeTray::new();
        tray.insert(make_badge(Anchor::BottomRight, BadgeState::Error, "stays"));
        tray.insert_until(
            make_badge(Anchor::BottomRight, BadgeState::Error, "goes"),
            at(4),
        );

        let early = (tray.retire_expired(at(3)), labels(&tray));
        let due = (tray.retire_expired(at(4)), labels(&tray));
        let again = tray.retire_expired(at(4));

        assert_eq!(
            (early, due, again),
            (
                (false, ["stays", "goes"].map(String::from).to_vec()),
                (true, vec!["stays".to_string()]),
                false
            ),
        );
    }
}
