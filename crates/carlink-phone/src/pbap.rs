//! Phone-book download decisions (spec 06 section 4.7), platform neutral.
//!
//! The obexd client on Linux (`linux::obex`) feeds what it observes into the
//! functions here, so the rules for "is the transfer finished" and "which file
//! is one of ours" are tested without a bus.

use std::time::Duration;

/// Pauses before a download that brought nothing is repeated, in minutes and in
/// order. After the last one only the regular refresh asks again, so a phone
/// that refuses is left in peace.
const RETRY_MIN: [u32; 3] = [2, 10, 30];

/// `true` when the phone book of a phone that stayed connected is to be read
/// again: the last download has ended, and enough time has passed since it
/// started. That is `refresh_min` minutes (`phone.contacts_refresh_min`, 0 for
/// never), or less after `failures` downloads in a row that brought nothing.
pub fn refresh_due(since_start: Duration, ended: bool, failures: u32, refresh_min: u32) -> bool {
    let retry = (failures as usize)
        .checked_sub(1)
        .and_then(|i| RETRY_MIN.get(i).copied());
    let refresh = (refresh_min > 0).then_some(refresh_min);
    let wait = retry.into_iter().chain(refresh).min();
    ended && wait.is_some_and(|min| since_start >= Duration::from_secs(u64::from(min) * 60))
}

/// How a phone-book transfer ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferEnd {
    /// The transfer finished (or its object is gone): read the file and let its
    /// content decide.
    Finished,
    /// obexd reported the transfer as failed.
    Failed,
}

/// Decides whether a transfer is over.
///
/// `status` is the last `Status` value of `org.bluez.obex.Transfer1` that was
/// seen, `object_gone` is `true` when obexd no longer knows the transfer
/// object. obexd removes the object in the same pass in which it sets the
/// status to `complete`, so a vanished object counts as finished; the
/// downloaded file then decides (a missing file is an error, an empty one an
/// empty book).
///
/// Returns `None` while the transfer is still running (`queued`, `active`, a
/// status this code does not know, or no status yet).
pub fn transfer_outcome(status: Option<&str>, object_gone: bool) -> Option<TransferEnd> {
    match status {
        Some("complete") => Some(TransferEnd::Finished),
        Some("error") => Some(TransferEnd::Failed),
        _ if object_gone => Some(TransferEnd::Finished),
        _ => None,
    }
}

/// `true` when a D-Bus error name says the object (or its interface) does not
/// exist any more.
pub fn is_object_gone_error(name: &str) -> bool {
    matches!(
        name,
        "org.freedesktop.DBus.Error.UnknownObject" | "org.freedesktop.DBus.Error.UnknownMethod"
    )
}

/// File name of a phone-book download: `pbap-<pid>-<n>.vcf`.
pub fn download_file_name(pid: u32, n: u32) -> String {
    format!("pbap-{pid}-{n}.vcf")
}

/// `true` for a file name [`download_file_name`] produces, from this or an
/// earlier process. Such files hold personal data and are removed when found.
pub fn is_download_file(name: &str) -> bool {
    let Some(middle) = name
        .strip_prefix("pbap-")
        .and_then(|rest| rest.strip_suffix(".vcf"))
    else {
        return false;
    };
    let mut parts = middle.split('-');
    let numeric = |part: Option<&str>| {
        part.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    };
    numeric(parts.next()) && numeric(parts.next()) && parts.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_phone_book_is_refreshed_after_the_configured_time() {
        let min = |m: u64| Duration::from_secs(m * 60);
        assert!(!refresh_due(min(719), true, 0, 720));
        assert!(refresh_due(min(720), true, 0, 720));
        // A download still running is left alone.
        assert!(!refresh_due(min(720), false, 0, 720));
        // 0 switches the refresh off.
        assert!(!refresh_due(min(1_000_000), true, 0, 0));
    }

    #[test]
    fn a_failed_download_is_repeated_a_few_times_only() {
        let min = |m: u64| Duration::from_secs(m * 60);
        for (failures, wait) in [(1, 2), (2, 10), (3, 30), (4, 720)] {
            assert!(!refresh_due(min(wait - 1), true, failures, 720));
            assert!(refresh_due(min(wait), true, failures, 720), "{failures}");
            assert!(!refresh_due(min(wait), false, failures, 720));
        }
        // The retries do not depend on the refresh, and never delay it.
        assert!(refresh_due(min(2), true, 1, 0));
        assert!(!refresh_due(min(1_000_000), true, 4, 0));
        assert!(refresh_due(min(5), true, 3, 5));
    }

    #[test]
    fn complete_finishes_and_error_fails() {
        assert_eq!(
            transfer_outcome(Some("complete"), false),
            Some(TransferEnd::Finished)
        );
        assert_eq!(
            transfer_outcome(Some("error"), false),
            Some(TransferEnd::Failed)
        );
        // A reported status wins over the object being gone.
        assert_eq!(
            transfer_outcome(Some("error"), true),
            Some(TransferEnd::Failed)
        );
        assert_eq!(
            transfer_outcome(Some("complete"), true),
            Some(TransferEnd::Finished)
        );
    }

    #[test]
    fn running_and_unknown_statuses_keep_waiting() {
        for status in [
            None,
            Some("queued"),
            Some("active"),
            Some("suspended"),
            Some(""),
        ] {
            assert_eq!(transfer_outcome(status, false), None, "{status:?}");
        }
    }

    #[test]
    fn a_vanished_transfer_object_counts_as_finished() {
        for status in [None, Some("queued"), Some("active"), Some("something new")] {
            assert_eq!(
                transfer_outcome(status, true),
                Some(TransferEnd::Finished),
                "{status:?}"
            );
        }
    }

    #[test]
    fn only_unknown_object_and_method_mean_gone() {
        assert!(is_object_gone_error(
            "org.freedesktop.DBus.Error.UnknownObject"
        ));
        assert!(is_object_gone_error(
            "org.freedesktop.DBus.Error.UnknownMethod"
        ));
        assert!(!is_object_gone_error("org.freedesktop.DBus.Error.NoReply"));
        assert!(!is_object_gone_error("org.bluez.obex.Error.Failed"));
        assert!(!is_object_gone_error(""));
    }

    #[test]
    fn download_files_are_recognised_by_name() {
        assert!(is_download_file(&download_file_name(4242, 0)));
        assert!(is_download_file("pbap-1-17.vcf"));
        assert!(!is_download_file("pbap-.vcf"));
        assert!(!is_download_file("pbap-1.vcf"));
        assert!(!is_download_file("pbap-1-2-3.vcf"));
        assert!(!is_download_file("pbap-a-1.vcf"));
        assert!(!is_download_file("contacts.json"));
        assert!(!is_download_file("pbap-1-2.vcf.bak"));
        assert!(!is_download_file("xpbap-1-2.vcf"));
    }
}
