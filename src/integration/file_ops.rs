use std::fs;
use std::io;
use std::path::Path;

pub(crate) fn remove_file_if_exists(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

#[cfg(windows)]
pub(crate) fn legacy_bash_hook_path(hook_path: &Path) -> std::path::PathBuf {
    hook_path.with_file_name("kelpie-agent-state.sh")
}

#[cfg(windows)]
pub(crate) fn remove_legacy_bash_hook_file(hook_path: &Path) -> io::Result<bool> {
    let legacy_path = legacy_bash_hook_path(hook_path);
    let content = match fs::read_to_string(&legacy_path) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };

    if content.contains("KELPIE_INTEGRATION_ID=") {
        fs::remove_file(legacy_path)?;
        return Ok(true);
    }

    Ok(false)
}

#[cfg(not(windows))]
pub(crate) fn remove_legacy_bash_hook_file(_hook_path: &Path) -> io::Result<bool> {
    Ok(false)
}

pub(crate) fn remove_dir_all_if_exists(path: &Path) -> io::Result<bool> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// Test helper: marks a fake agent binary executable.
#[cfg(test)]
pub(crate) fn make_executable(_path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut perms = fs::metadata(_path)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(_path, perms)?;
    }

    Ok(())
}

static NEXT_ASSET_TEMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Writes a Kelpie-managed asset (hook script, plugin file) at `path` without
/// writing through a link: a symbolic link, junction, hard-linked file or
/// non-file at `path` is refused, and the new content is written to a
/// temporary file in the same directory and renamed over `path` [CWE-59].
/// User config files go through `config_file::write_config` instead, which
/// follows a symlinked config on purpose.
pub(crate) fn write_managed_asset(
    path: impl AsRef<Path>,
    contents: impl AsRef<[u8]>,
) -> io::Result<()> {
    write_asset(path.as_ref(), contents.as_ref(), false)
}

/// `write_managed_asset` for a hook script: on Unix the file is made
/// executable (0755) through the staged file's handle before it is renamed
/// into place, so the mode change cannot land on another file.
pub(crate) fn write_managed_hook(
    path: impl AsRef<Path>,
    contents: impl AsRef<[u8]>,
) -> io::Result<()> {
    write_asset(path.as_ref(), contents.as_ref(), true)
}

/// Refuses a managed asset path that is a link, a non-file, a hard-linked
/// file or a file the user cannot write (a read-only file is not replaced just
/// because its directory is writable). Returns the existing file's metadata
/// when there is one. Installs that write several assets call this for all of
/// them before the first write.
pub(crate) fn check_managed_target(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(io::Error::other(format!(
            "refusing to write {}: it is a symbolic link or junction; remove it and install again",
            path.display()
        ))),
        Ok(metadata) if !metadata.is_file() => Err(io::Error::other(format!(
            "refusing to write {}: it is not a regular file",
            path.display()
        ))),
        Ok(_) if crate::platform::config_file_link_count(path)? > 1 => {
            Err(io::Error::other(format!(
                "refusing to write {}: it has more than one hard link; remove it and install again",
                path.display()
            )))
        }
        Ok(metadata) => {
            // Opening for write (no truncation) applies the file's own mode bits and
            // ACL, as the in-place write before staged replacement did.
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .map_err(|err| {
                    io::Error::new(
                        err.kind(),
                        format!("refusing to replace {}: {err}", path.display()),
                    )
                })?;
            Ok(Some(metadata))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn write_asset(path: &Path, contents: &[u8], executable: bool) -> io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::Ordering;

    let existing = check_managed_target(path)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    for _ in 0..128 {
        let sequence = NEXT_ASSET_TEMP.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(
            ".kelpie-asset-{}-{sequence}.tmp",
            std::process::id()
        ));
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        };
        let written = file
            .write_all(contents)
            .and_then(|()| set_staged_mode(&file, existing.as_ref(), executable))
            .and_then(|()| file.sync_all());
        drop(file);
        if let Err(err) = written.and_then(|()| fs::rename(&temporary, path)) {
            let _ = fs::remove_file(&temporary);
            return Err(err);
        }
        return Ok(());
    }
    Err(io::Error::other(format!(
        "could not create a temporary file in {}",
        parent.display()
    )))
}

/// Unix: a hook gets 0755; any other asset keeps the mode of the file it
/// replaces (a new one keeps the umask default). Set on the open handle.
/// Windows: the staged file takes the directory's inherited ACL; a file-specific
/// ACL on the replaced file is not copied (only write access to it is checked).
fn set_staged_mode(
    _file: &fs::File,
    _existing: Option<&fs::Metadata>,
    _executable: bool,
) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if _executable {
            Some(0o755)
        } else {
            _existing.map(|metadata| metadata.permissions().mode() & 0o7777)
        };
        if let Some(mode) = mode {
            _file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod managed_asset_tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kelpie-asset-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn writes_and_replaces_a_regular_file() {
        let dir = temp_dir("plain");
        let path = dir.join("hook.sh");
        write_managed_asset(&path, "one").unwrap();
        write_managed_asset(&path, "two").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "two");
        let leftovers = fs::read_dir(&dir).unwrap().count();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(leftovers, 1, "no temporary file left behind");
    }

    #[cfg(unix)]
    #[test]
    fn a_hook_is_executable_and_an_asset_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mode");
        let hook = dir.join("hook.sh");
        write_managed_hook(&hook, "#!/bin/sh").unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&hook), 0o755);
        let plugin = dir.join("plugin.ts");
        fs::write(&plugin, "old").unwrap();
        fs::set_permissions(&plugin, fs::Permissions::from_mode(0o600)).unwrap();
        write_managed_asset(&plugin, "new").unwrap();
        let kept = mode(&plugin);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(kept, 0o600);
    }

    #[test]
    fn a_read_only_file_is_not_replaced() {
        // MEDIUM 8: the directory is writable, the file is not.
        let dir = temp_dir("readonly");
        let path = dir.join("extension.ts");
        fs::write(&path, "old").unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions.clone()).unwrap();
        let refused = write_managed_asset(&path, "new");
        let checked = check_managed_target(&path);
        let kept = fs::read_to_string(&path).unwrap();
        #[allow(clippy::permissions_set_readonly_false)] // test cleanup of its own file
        permissions.set_readonly(false);
        fs::set_permissions(&path, permissions).unwrap();
        let leftovers = fs::read_dir(&dir).unwrap().count();
        let _ = fs::remove_dir_all(&dir);
        assert!(refused.is_err());
        assert!(checked.is_err(), "the pre-write check refuses it too");
        assert_eq!(kept, "old");
        assert_eq!(leftovers, 1, "no temporary file left behind");
    }

    #[test]
    fn refuses_a_link_and_a_hard_linked_file() {
        let dir = temp_dir("link");
        let other = dir.join("other.txt");
        fs::write(&other, "keep").unwrap();
        let hard = dir.join("hard.sh");
        fs::hard_link(&other, &hard).unwrap();
        assert!(write_managed_asset(&hard, "x").is_err());
        let link = dir.join("link.sh");
        if super::super::test_support::symlink_file(&other, &link) {
            assert!(write_managed_asset(&link, "x").is_err());
        }
        let kept = fs::read_to_string(&other).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(kept, "keep");
    }
}
