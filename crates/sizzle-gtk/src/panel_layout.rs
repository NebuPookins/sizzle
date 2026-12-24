//! Widths of the two side panels, derived from the user's preferred widths.
//!
//! The layout is `projects | content | git`. In a window too narrow for the
//! preferences the git panel gives up width first, down to [`FLOOR`], then the
//! project list; below both floors the git panel goes first again. Only
//! [`preference_after_move`] says anything about preferences.

/// Width a panel keeps for as long as the window allows it.
const FLOOR: i32 = 120;

/// What the project list has to leave room for when a git panel is shown.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GitReservation {
    pub preferred: i32,
    /// Minimum width of the content next to the git panel.
    pub content_min: i32,
    pub handle: i32,
}

/// Width of the project list in a `width` wide window. `rest_min` is the least
/// that everything right of its divider can be given.
pub(crate) fn projects_width(
    preferred: i32,
    width: i32,
    handle: i32,
    rest_min: i32,
    git: Option<GitReservation>,
) -> i32 {
    let hard_limit = (width - handle - rest_min).max(0);
    let wanted = match git {
        None => preferred,
        Some(git) => {
            let room = (width - handle - git.handle - git.content_min).max(0);
            let git_floor = git.preferred.min(FLOOR);
            let floor = preferred.min(FLOOR);
            preferred.min((room - git_floor).max(floor)).min(room)
        }
    };
    wanted.min(hard_limit).max(0)
}

/// Width of the git panel in a `width` wide project page.
pub(crate) fn git_width(preferred: i32, width: i32, handle: i32, content_min: i32) -> i32 {
    preferred.min(width - handle - content_min).max(0)
}

/// How much of its width the project list would give up if the user asked for
/// as much git panel as possible. Takes what [`projects_width`] takes, plus the
/// width the list currently has.
pub(crate) fn projects_yield(
    current: i32,
    preferred: i32,
    width: i32,
    handle: i32,
    rest_min: i32,
    git: GitReservation,
) -> i32 {
    let greedy = GitReservation {
        preferred: i32::MAX,
        ..git
    };
    (current - projects_width(preferred, width, handle, rest_min, Some(greedy))).max(0)
}

/// Widest the user can drag the git panel: the room on its page, plus what the
/// project list can still give up.
pub(crate) fn git_drag_limit(width: i32, handle: i32, content_min: i32, yieldable: i32) -> i32 {
    (width - handle - content_min + yieldable).max(0)
}

/// The preference after the user's divider move reached `side`. `before` is the
/// preference when the move started, `limit` the widest the panel can be now.
///
/// A panel squeezed below its preference sits at its limit, so ending a move
/// there (by returning, cancelling or pushing further) keeps the preference.
pub(crate) fn preference_after_move(before: i32, side: i32, limit: i32) -> i32 {
    let limit = limit.max(0);
    let side = side.clamp(0, limit);
    if side == limit && before >= limit {
        before
    } else {
        side
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (projects, git) for a window with 1px handles and 400px of content.
    fn layout(width: i32, projects: i32, git: i32) -> (i32, i32) {
        let reservation = GitReservation {
            preferred: git,
            content_min: 400,
            handle: 1,
        };
        let left = projects_width(projects, width, 1, 401, Some(reservation));
        (left, git_width(git, width - 1 - left, 1, 400))
    }

    #[test]
    fn wide_window_gives_both_panels_their_preferred_width() {
        assert_eq!(layout(2000, 240, 300), (240, 300));
    }

    #[test]
    fn git_shrinks_first_then_projects() {
        assert_eq!(layout(402 + 240 + 200, 240, 300), (240, 200));
        assert_eq!(layout(402 + 240 + 120, 240, 300), (240, 120));
        assert_eq!(layout(402 + 180 + 120, 240, 300), (180, 120));
        assert_eq!(layout(402 + 120 + 120, 240, 300), (120, 120));
    }

    #[test]
    fn below_both_floors_git_gives_way_first_and_nothing_goes_negative() {
        assert_eq!(layout(402 + 120 + 50, 240, 300), (120, 50));
        assert_eq!(layout(402 + 70, 240, 300), (70, 0));
        assert_eq!(layout(10, 240, 300), (0, 0));
    }

    #[test]
    fn preference_narrower_than_the_floor_is_not_widened() {
        assert_eq!(layout(2000, 50, 60), (50, 60));
        assert_eq!(layout(402 + 110, 50, 300), (50, 60));
    }

    #[test]
    fn a_move_ending_at_the_limit_keeps_a_wider_preference() {
        assert_eq!(preference_after_move(300, 120, 120), 300);
        assert_eq!(preference_after_move(300, 500, 120), 300);
        assert_eq!(preference_after_move(120, 120, 120), 120);
    }

    #[test]
    fn a_move_ending_elsewhere_is_remembered() {
        assert_eq!(preference_after_move(300, 110, 120), 110);
        assert_eq!(preference_after_move(300, -5, 120), 0);
        assert_eq!(preference_after_move(100, 120, 120), 120);
        assert_eq!(preference_after_move(300, 400, 700), 400);
    }

    /// Projects width, git width and the git drag limit, for the same window
    /// as `layout`.
    fn with_git_limit(width: i32, projects: i32, git: i32) -> (i32, i32, i32) {
        let reservation = GitReservation {
            preferred: git,
            content_min: 400,
            handle: 1,
        };
        let (left, right) = layout(width, projects, git);
        let yieldable = projects_yield(left, projects, width, 1, 401, reservation);
        let limit = git_drag_limit(width - 1 - left, 1, 400, yieldable);
        (left, right, limit)
    }

    #[test]
    fn git_dragged_under_the_floor_can_be_dragged_back_to_it() {
        // The project list takes the space git released, and offers it back.
        assert_eq!(with_git_limit(402 + 180 + 120, 240, 50), (240, 50, 120));
        assert_eq!(with_git_limit(402 + 180 + 120, 240, 300), (180, 120, 120));
    }

    #[test]
    fn git_drag_limit_is_what_the_narrow_window_rules_would_give_at_most() {
        for width in [0, 300, 472, 522, 642, 702, 862, 2000] {
            for git in [0, 50, 120, 300] {
                let (_, _, limit) = with_git_limit(width, 240, git);
                assert_eq!(limit, layout(width, 240, i32::MAX).1, "{width} {git}");
            }
        }
    }

    #[test]
    fn without_a_git_panel_only_the_rest_limits_the_projects() {
        assert_eq!(projects_width(240, 2000, 1, 400, None), 240);
        assert_eq!(projects_width(240, 501, 1, 400, None), 100);
        assert_eq!(projects_width(240, 100, 1, 400, None), 0);
    }
}
