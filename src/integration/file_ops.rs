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
    use std::io::Write;
    use std::sync::atomic::Ordering;

    let path = path.as_ref();
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(io::Error::other(format!(
                "refusing to write {}: it is a symbolic link or junction; remove it and install again",
                path.display()
            )));
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(io::Error::other(format!(
                "refusing to write {}: it is not a regular file",
                path.display()
            )));
        }
        Ok(_) if crate::platform::config_file_link_count(path)? > 1 => {
            return Err(io::Error::other(format!(
                "refusing to write {}: it has more than one hard link; remove it and install again",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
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
            .write_all(contents.as_ref())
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
