use std::ffi::{OsStr, OsString};

pub(super) fn get(
    mut changes: impl Iterator<Item = (impl AsRef<OsStr>, Option<impl AsRef<OsStr>>)>,
    key: &str,
) -> Option<OsString> {
    match changes
        .find(|(k, _)| k.as_ref() == key || (cfg!(windows) && k.as_ref().eq_ignore_ascii_case(key)))
    {
        Some((_, value)) => value.map(|v| v.as_ref().to_owned()),
        None => std::env::var_os(key),
    }
}
