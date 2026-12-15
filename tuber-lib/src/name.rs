//! Names and tags go inside a command line, so each is checked before it is
//! sent: one holding a space or a CRLF would split the line, and the rest of it
//! would run as a command of its own.

use crate::error::{Error, Result};

/// Longest tube, group, owner or entry name tuber accepts, in bytes.
pub(crate) const MAX_NAME_LEN: usize = 200;

/// Check a tube, group, owner or entry name against tuber's tube-name rules:
/// up to 200 bytes of letters, digits and `- + / ; . $ _ ( )`, not starting
/// with `-`. `what` names it in the error: `"tube name"`, say.
///
/// Every method that sends a name checks it first, so there is no need to
/// call this before one; it is for refusing a bad name before connecting.
pub fn check_name(what: &str, name: &str) -> Result<()> {
    if !is_valid_name(name) {
        return Err(Error::InvalidInput(format!("invalid {what} {name:?}")));
    }
    Ok(())
}

/// Check a reason for burying a job: what a name can hold, and colons, though
/// not one at the end, so an exception's class fits (`Net::ReadTimeout`). It's
/// a name, not a message.
///
/// As with [`check_name`], every method that sends one checks it first.
pub fn check_reason(reason: &str) -> Result<()> {
    if reason.ends_with(':') || !is_valid_name(&reason.replace(':', "_")) {
        return Err(Error::InvalidInput(format!(
            "invalid reason {reason:?}: it's one word, such as Net::ReadTimeout, not a message"
        )));
    }
    Ok(())
}

fn is_valid_name(name: &str) -> bool {
    let valid_byte = |b: u8| b.is_ascii_alphanumeric() || b"-+/;.$_()".contains(&b);
    !name.is_empty() && name.len() <= MAX_NAME_LEN && !name.starts_with('-') && name.bytes().all(valid_byte)
}

/// True for a tag as tuber parses one: `idp:<key>[:<ttl>]`,
/// `con:<key>[:<limit>]` with a limit of at least 1, `grp:<group>`,
/// `aft:<group>`, and `catchup:<secs>`. The last colon in an `idp:` or `con:`
/// value starts its number, so a key can't hold one.
pub(crate) fn is_tuber_tag(tag: &str) -> bool {
    let key_and_number = |value: &str, min: u32| match value.rsplit_once(':') {
        Some((key, n)) => is_valid_name(key) && n.parse::<u32>().is_ok_and(|n| n >= min),
        None => is_valid_name(value),
    };
    if let Some(value) = tag.strip_prefix("idp:") {
        key_and_number(value, 0)
    } else if let Some(value) = tag.strip_prefix("con:") {
        key_and_number(value, 1)
    } else if let Some(group) = tag.strip_prefix("grp:").or_else(|| tag.strip_prefix("aft:")) {
        is_valid_name(group)
    } else if let Some(secs) = tag.strip_prefix("catchup:") {
        secs.parse::<u32>().is_ok()
    } else {
        false
    }
}

/// Check a `put` tag. Tags are passed through as given, so tuber is the judge
/// of what they mean; this only refuses what would break the line: an empty
/// tag, whitespace, or a control byte.
pub(crate) fn check_tag(tag: &str) -> Result<()> {
    if tag.is_empty() || tag.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err(Error::InvalidInput(format!("invalid tag {tag:?}: a tag can't be empty or hold spaces")));
    }
    Ok(())
}

/// Build the tuber tags a [`put_tagged`] carries, checked as tuber will read
/// them.
///
/// Keys and group names keep to tube-name rules, which have no colon. That
/// rules out the trap in writing them by hand: in `idp:series:123` the last
/// colon starts a TTL, so the key is `series`, not `series:123`.
///
/// [`put_tagged`]: crate::TuberClient::put_tagged
pub mod tag {
    use super::check_name;
    use crate::error::{Error, Result};

    /// `idp:<key>`: drop the put if a live job with this key is in the tube.
    pub fn idp(key: &str) -> Result<String> {
        check_name("idempotency key", key)?;
        Ok(format!("idp:{key}"))
    }

    /// `idp:<key>:<ttl>`: as [`idp`], and keep the key for `ttl` seconds
    /// after the job is deleted, so a put that soon after is dropped too.
    pub fn idp_for(key: &str, ttl: u32) -> Result<String> {
        check_name("idempotency key", key)?;
        Ok(format!("idp:{key}:{ttl}"))
    }

    /// `grp:<name>`: add the job to a group, for an [`after`] job to wait on.
    pub fn group(name: &str) -> Result<String> {
        check_name("group name", name)?;
        Ok(format!("grp:{name}"))
    }

    /// `aft:<group>`: hold the job until the group's jobs are done. Tuber
    /// checks the group once, when the job is put or its delay is up, so put
    /// the group's jobs first.
    pub fn after(group: &str) -> Result<String> {
        check_name("group name", group)?;
        Ok(format!("aft:{group}"))
    }

    /// `con:<key>`: at most one job with this key reserved at a time.
    pub fn concurrency(key: &str) -> Result<String> {
        check_name("concurrency key", key)?;
        Ok(format!("con:{key}"))
    }

    /// `con:<key>:<limit>`: at most `limit` jobs with this key reserved at a
    /// time. Jobs that declare different limits get the smallest among those
    /// ready or reserved.
    pub fn concurrency_limit(key: &str, limit: u32) -> Result<String> {
        check_name("concurrency key", key)?;
        if limit == 0 {
            return Err(Error::InvalidInput(format!("concurrency limit for {key} must be at least 1")));
        }
        Ok(format!("con:{key}:{limit}"))
    }
}

#[cfg(test)]
mod tests {
    use super::check_reason;
    use crate::tag;

    /// As tuber's parse_reason has it.
    #[test]
    fn a_reason_is_a_name_that_may_hold_colons() {
        for ok in ["Net::ReadTimeout", "KeyError", "exit-3", ":a", &"x".repeat(200)] {
            assert!(check_reason(ok).is_ok(), "{ok:?}");
        }
        for bad in ["", "timed out", "-x", "Net::", ":", "a\r\nb", "caf\u{e9}", &"x".repeat(201)] {
            assert!(check_reason(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn tags_are_built_as_tuber_reads_them() {
        assert_eq!(tag::idp("welcome-42").unwrap(), "idp:welcome-42");
        assert_eq!(tag::idp_for("welcome-42", 3600).unwrap(), "idp:welcome-42:3600");
        assert_eq!(tag::group("batch-1").unwrap(), "grp:batch-1");
        assert_eq!(tag::after("batch-1").unwrap(), "aft:batch-1");
        assert_eq!(tag::concurrency("user-42").unwrap(), "con:user-42");
        assert_eq!(tag::concurrency_limit("user-42", 3).unwrap(), "con:user-42:3");
    }

    /// A colon in a key would be read as the TTL or limit separator, so
    /// `idp:series:123` is key `series` with a 123s TTL. Keys keep to
    /// tube-name rules, which have no colon.
    #[test]
    fn a_key_tuber_would_misread_is_refused() {
        assert!(tag::idp("series:123").is_err());
        assert!(tag::group("a b").is_err());
        assert!(tag::concurrency("").is_err());
        assert!(tag::concurrency_limit("user-42", 0).is_err());
    }
}
