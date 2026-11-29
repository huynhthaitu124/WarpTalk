//! Meeting bot rules (pure): lifecycle states, which transitions a worker may report, and
//! which meeting links a bot can join.

use std::time::Duration;

/// Default name shown in the meeting's participant list.
pub const DEFAULT_BOT_NAME: &str = "WarpBot";
/// A worker that has not reported for this long has lost its bot.
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(90);
/// A queued bot that no worker picked up within this window fails with `no_worker`.
pub const QUEUE_TIMEOUT: Duration = Duration::from_secs(300);
/// At most this many live bots per workspace.
pub const MAX_ACTIVE_BOTS_PER_WORKSPACE: i64 = 5;
pub const MAX_STATUS_DETAIL_CHARS: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotStatus {
    /// Waiting for a worker.
    Queued,
    /// A worker is opening the meeting page.
    Joining,
    /// "Ask to join" was sent; the host has to admit the bot.
    WaitingAdmission,
    /// In the call and streaming audio.
    InCall,
    /// Asked to leave; the worker is hanging up.
    Leaving,
    /// Left normally (asked, meeting over, alone in the call).
    Ended,
    /// Could not join or lost the call; `status_detail` says why.
    Failed,
}

impl BotStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Joining => "joining",
            Self::WaitingAdmission => "waiting_admission",
            Self::InCall => "in_call",
            Self::Leaving => "leaving",
            Self::Ended => "ended",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "queued" => Self::Queued,
            "joining" => Self::Joining,
            "waiting_admission" => Self::WaitingAdmission,
            "in_call" => Self::InCall,
            "leaving" => Self::Leaving,
            "ended" => Self::Ended,
            "failed" => Self::Failed,
            _ => return None,
        })
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Ended | Self::Failed)
    }

    /// Whether a worker may move a bot from `self` to `next`. Terminal states never change;
    /// reporting the current state again is a heartbeat.
    pub fn can_become(&self, next: BotStatus) -> bool {
        use BotStatus::*;
        if self.is_terminal() {
            return false;
        }
        if *self == next {
            return true;
        }
        match next {
            Queued => false,
            Joining => *self == Queued,
            WaitingAdmission => matches!(self, Queued | Joining),
            InCall => matches!(self, Queued | Joining | WaitingAdmission),
            Leaving | Ended | Failed => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeetingLinkError {
    Empty,
    TooLong,
    Unsupported,
}

/// Normalise a meeting link the bot can join, returning `(platform, url)`. Only Google Meet
/// for now: `https://meet.google.com/abc-defg-hij` (scheme optional, query kept, fragment
/// dropped).
pub fn parse_meeting_link(raw: &str) -> Result<(&'static str, String), MeetingLinkError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(MeetingLinkError::Empty);
    }
    if s.chars().count() > 1000 {
        return Err(MeetingLinkError::TooLong);
    }
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    let rest = rest.split('#').next().unwrap_or(rest);
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if !host.eq_ignore_ascii_case("meet.google.com") {
        return Err(MeetingLinkError::Unsupported);
    }
    let (code, query) = path.split_once('?').unwrap_or((path, ""));
    let code = code.trim_end_matches('/').to_ascii_lowercase();
    if !is_meet_code(&code) {
        return Err(MeetingLinkError::Unsupported);
    }
    let url = if query.is_empty() {
        format!("https://meet.google.com/{code}")
    } else {
        format!("https://meet.google.com/{code}?{query}")
    };
    Ok(("google_meet", url))
}

/// `abc-defg-hij` (3-4-3 lowercase letters) or a `lookup/...` alias.
fn is_meet_code(code: &str) -> bool {
    let parts: Vec<&str> = code.split('-').collect();
    if parts.len() == 3
        && [3, 4, 3]
            .iter()
            .zip(&parts)
            .all(|(n, p)| p.len() == *n && p.chars().all(|c| c.is_ascii_lowercase()))
    {
        return true;
    }
    code.strip_prefix("lookup/").is_some_and(|a| {
        !a.is_empty() && a.len() <= 64 && a.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

/// Trimmed bot name, default when empty, `None` when too long.
pub fn clean_bot_name(raw: Option<&str>) -> Option<String> {
    match raw.map(str::trim) {
        None | Some("") => Some(DEFAULT_BOT_NAME.to_owned()),
        Some(n) if n.chars().count() > 100 => None,
        Some(n) => Some(n.to_owned()),
    }
}

/// Truncate a worker's free-text detail to the column size.
pub fn clip_detail(detail: Option<&str>) -> Option<String> {
    detail
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map(|d| d.chars().take(MAX_STATUS_DETAIL_CHARS).collect())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn meet_links_are_normalised() {
        assert_eq!(
            parse_meeting_link(" meet.google.com/ABC-defg-hij/ ").unwrap(),
            (
                "google_meet",
                "https://meet.google.com/abc-defg-hij".to_owned()
            )
        );
        assert_eq!(
            parse_meeting_link("https://meet.google.com/abc-defg-hij?authuser=1#x")
                .unwrap()
                .1,
            "https://meet.google.com/abc-defg-hij?authuser=1"
        );
        assert!(parse_meeting_link("https://meet.google.com/lookup/team-sync").is_ok());
    }

    #[test]
    fn other_links_are_rejected() {
        for bad in [
            "",
            "https://zoom.us/j/123",
            "https://meet.google.com/",
            "https://meet.google.com/abc-def-hij",
            "https://meet.google.com.evil.com/abc-defg-hij",
            "https://evil.com/meet.google.com/abc-defg-hij",
        ] {
            assert!(parse_meeting_link(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn transitions_only_move_forward() {
        use BotStatus::*;
        assert!(Queued.can_become(Joining));
        assert!(Joining.can_become(WaitingAdmission));
        assert!(WaitingAdmission.can_become(InCall));
        assert!(InCall.can_become(InCall));
        assert!(InCall.can_become(Ended));
        assert!(!InCall.can_become(Joining));
        assert!(!Ended.can_become(Failed));
        assert!(!Failed.can_become(InCall));
        for s in [
            Queued,
            Joining,
            WaitingAdmission,
            InCall,
            Leaving,
            Ended,
            Failed,
        ] {
            assert_eq!(BotStatus::parse(s.as_str()), Some(s));
        }
    }

    #[test]
    fn names_and_details_are_bounded() {
        assert_eq!(clean_bot_name(None).as_deref(), Some(DEFAULT_BOT_NAME));
        assert_eq!(
            clean_bot_name(Some("  Ana bot ")).as_deref(),
            Some("Ana bot")
        );
        assert!(clean_bot_name(Some(&"x".repeat(101))).is_none());
        assert_eq!(clip_detail(Some(&"y".repeat(900))).unwrap().len(), 500);
        assert!(clip_detail(Some("  ")).is_none());
    }
}
