//! Typing a message into a running CLI agent and submitting it, for the
//! all-projects agent's nudges. Only used for CLI sessions that agent started.
//!
//! The submit key per CLI was measured live (Nov 2026, macOS) by pasting a
//! prompt with bracketed paste and checking whether the CLI answered:
//! - Claude Code 2.1.325: Alt+M does nothing; Enter submits.
//! - Codex 0.170.0: Alt+M does nothing; Enter submits.
//! - Antigravity 1.5.21: Alt+M submits.
//!
//! Versions below the probed one, or on a newer major, are refused: the key
//! could mean something else there. Re-probe before raising a floor.

use super::launcher::parse_version;
use super::AgentKind;

/// Key sequence that submits a pasted message in `agent`.
fn submit_key(agent: AgentKind) -> &'static [u8] {
    match agent {
        AgentKind::Claude | AgentKind::Codex => b"\r",
        AgentKind::Antigravity => b"\x1bm",
    }
}

/// Lowest probed version, per CLI.
fn verified_floor(agent: AgentKind) -> (u64, u64, u64) {
    match agent {
        AgentKind::Claude => (2, 1, 325),
        AgentKind::Codex => (0, 170, 0),
        AgentKind::Antigravity => (1, 5, 21),
    }
}

/// Whether nudging has been verified for this CLI version.
pub fn nudge_supported(agent: AgentKind, version: Option<&str>) -> Result<(), String> {
    let floor = verified_floor(agent);
    let Some(found) = version.and_then(parse_version) else {
        return Err(format!(
            "{}'s version is unknown, so Rustic can't tell how to submit a message to it.",
            agent.label()
        ));
    };
    // A Codex 0.x minor release can change the UI as much as a major one.
    let same_line = if agent == AgentKind::Codex {
        found.0 == floor.0 && found.1 == floor.1
    } else {
        found.0 == floor.0
    };
    if found < floor || !same_line {
        return Err(format!(
            "messaging {} {}.{}.{} is not verified (checked against {}.{}.{}).",
            agent.label(),
            found.0,
            found.1,
            found.2,
            floor.0,
            floor.1,
            floor.2
        ));
    }
    Ok(())
}

/// The two writes that deliver `text`: a bracketed paste, then the submit key.
/// Sent separately with a short pause, so the CLI has taken in the paste
/// before it sees the key. Newlines inside the text stay part of the paste.
pub fn nudge_writes(agent: AgentKind, text: &str) -> (Vec<u8>, Vec<u8>) {
    let body = text.trim().replace("\x1b[201~", "");
    let mut paste = b"\x1b[200~".to_vec();
    paste.extend_from_slice(body.as_bytes());
    paste.extend_from_slice(b"\x1b[201~");
    (paste, submit_key(agent).to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submit_keys_match_the_probe() {
        assert_eq!(nudge_writes(AgentKind::Claude, "hi").1, b"\r");
        assert_eq!(nudge_writes(AgentKind::Codex, "hi").1, b"\r");
        assert_eq!(nudge_writes(AgentKind::Antigravity, "hi").1, b"\x1bm");
    }

    #[test]
    fn paste_is_bracketed_and_cannot_be_closed_early() {
        let (paste, _) = nudge_writes(AgentKind::Claude, " a\x1b[201~b \n");
        assert_eq!(paste, b"\x1b[200~ab\x1b[201~");
    }

    #[test]
    fn only_verified_versions_are_allowed() {
        assert!(nudge_supported(AgentKind::Claude, Some("2.1.337")).is_ok());
        assert!(nudge_supported(AgentKind::Claude, Some("2.1.300")).is_err());
        assert!(nudge_supported(AgentKind::Claude, Some("3.0.0")).is_err());
        assert!(nudge_supported(AgentKind::Codex, Some("0.170.4")).is_ok());
        assert!(nudge_supported(AgentKind::Codex, Some("0.171.0")).is_err());
        assert!(nudge_supported(AgentKind::Antigravity, Some("1.5.21")).is_ok());
        assert!(nudge_supported(AgentKind::Antigravity, Some("1.5.11")).is_err());
        assert!(nudge_supported(AgentKind::Antigravity, None).is_err());
    }
}
