use std::path::{Component, Path, PathBuf};

// Foundation may omit /private, whereas realpath normally includes it.
fn normalized(path: &Path) -> &Path {
    match path.strip_prefix("/private") {
        Ok(relative) if relative.starts_with("var") => relative,
        _ => path.strip_prefix("/").unwrap_or(path),
    }
}

fn container_id(path: &Path) -> bool {
    path.file_name()
        .and_then(|part| part.to_str())
        .is_some_and(|part| {
            part.len() == 36
                && part.bytes().enumerate().all(|(i, byte)| match i {
                    8 | 13 | 18 | 23 => byte == b'-',
                    _ => byte.is_ascii_hexdigit(),
                })
        })
}

/// iOS may allocate a new data-container UUID at upgrade. Only replace that
/// UUID in a path already authorized as an internal Documents location.
pub(super) fn relocated_path(root: &Path, approved: &Path, documents: &Path) -> Option<PathBuf> {
    if !root.has_root()
        || !approved.has_root()
        || !documents.has_root()
        || normalized(root) != normalized(approved)
        || documents.file_name()? != "Documents"
    {
        return None;
    }
    let current = normalized(documents).parent()?;
    let mut parts = normalized(root)
        .strip_prefix(current.parent()?)
        .ok()?
        .components();
    let Component::Normal(previous) = parts.next()? else {
        return None;
    };
    if !container_id(current)
        || !container_id(Path::new(previous))
        || parts.next()? != Component::Normal("Documents".as_ref())
    {
        return None;
    }
    let tail = parts.as_path();
    tail.components()
        .all(|part| matches!(part, Component::Normal(_)))
        .then(|| documents.join(tail))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_shared_subfolder_and_normalizes_private_prefix() {
        let old = Path::new(
            "/var/mobile/Containers/Data/Application/F1A269B2-A601-48FB-B984-BF36F5AA5620/Documents/Sync/Documents/a",
        );
        let previous = Path::new("/private").join(old.strip_prefix("/").unwrap());
        let new = Path::new(
            "/private/var/mobile/Containers/Data/Application/88FF874A-E8DD-428E-9A72-12792CB270E4/Documents",
        );
        assert_eq!(
            relocated_path(old, &previous, new),
            Some(new.join("Sync/Documents/a"))
        );
        assert_eq!(relocated_path(new, new, new), Some(new.into()));
    }

    #[test]
    fn never_rebases_other_locations_or_a_changed_scope() {
        let new = Path::new(
            "/var/mobile/Containers/Data/Application/88FF874A-E8DD-428E-9A72-12792CB270E4/Documents",
        );
        for path in [
            "/var/mobile/Containers/Shared/Application/F1A269B2-A601-48FB-B984-BF36F5AA5620/Documents/a",
            "/var/mobile/Containers/Data/Application/other/Documents/a",
            "/var/mobile/Containers/Data/Application/F1A269B2-A601-48FB-B984-BF36F5AA5620/Library/Documents/a",
            "/var/mobile/Containers/Data/Application/F1A269B2-A601-48FB-B984-BF36F5AA5620/Documents/../Library",
        ] {
            assert_eq!(relocated_path(Path::new(path), Path::new(path), new), None);
        }
        assert_eq!(relocated_path(new, &new.join("other"), new), None);
    }
}
