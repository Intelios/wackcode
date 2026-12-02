//! Helpers the tools share: paths, input parsing, and keeping output a size a model can take.

use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde_json::Value;
use wack_agent::ToolContext;

/// A tool result never exceeds these, whichever is reached first.
pub const MAX_LINES: usize = 2_000;
pub const MAX_BYTES: usize = 50 * 1024;

pub fn parse<T: DeserializeOwned>(input: Value) -> Result<T, String> {
    serde_json::from_value(input).map_err(|error| format!("The tool's input is wrong: {error}."))
}

/// The path `tool` should use for one the model wrote. Every file tool takes its paths here, so a
/// confined run (a Chat chat, `ToolContext::confine`) can never reach a path that was not
/// checked: it gets back the checked, real location or the reason it was refused.
///
/// Models copy paths from where they saw them, so the path as written is tried first and then
/// the other ways it may have been meant ([`spellings`]): the first that names something on disk
/// wins. When none does (a file about to be written), the first whose folder exists does, else
/// the path as written. In a confined run every spelling goes through the same check.
pub fn resolve(context: &ToolContext<'_>, tool: &str, raw: &str) -> Result<PathBuf, String> {
    let locate = |spelling: &str| match &context.confine {
        Some(root) => crate::confine::confine(tool, spelling, root),
        None => Ok(join(&context.cwd, spelling)),
    };
    let spellings = spellings(raw);
    let mut unborn = Vec::new();
    for spelling in &spellings {
        if let Ok(path) = locate(spelling) {
            if std::fs::symlink_metadata(&path).is_ok() {
                return Ok(path);
            }
            unborn.push(path);
        }
    }
    if let Some(path) = unborn.into_iter().find(|path| path.parent().is_some_and(Path::is_dir)) {
        return Ok(path);
    }
    locate(&spellings[0])
}

/// Spaces macOS and editors write that a model retypes as plain ones.
const UNICODE_SPACES: [char; 15] = [
    '\u{00A0}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}', '\u{2006}', '\u{2007}', '\u{2008}',
    '\u{2009}', '\u{200A}', '\u{202F}', '\u{205F}', '\u{3000}',
];

/// The ways a path the model wrote may have been meant, the path as written (trimmed) first:
/// - without the `@` of the composer's `@path` and `@"path with spaces"` mentions, and without
///   quotes around it;
/// - a `file://` address as the path it names;
/// - with odd spaces as plain ones, and then macOS's own spellings that a model retypes plainly:
///   the narrow no-break space before AM/PM in a screenshot's name ("… at 10.15.32 AM.png") and
///   the curly apostrophe in localised ones ("Capture d’écran").
///
/// APFS looks names up regardless of Unicode normalisation, so composed and decomposed accents
/// need no spelling of their own.
pub fn spellings(raw: &str) -> Vec<String> {
    let written = raw.trim();
    let mut bases = vec![written.to_string()];
    let mut unwrapped = written.strip_prefix('@').unwrap_or(written).trim();
    for quote in ['"', '\'', '`'] {
        if unwrapped.len() >= 2 && unwrapped.starts_with(quote) && unwrapped.ends_with(quote) {
            unwrapped = &unwrapped[1..unwrapped.len() - 1];
        }
    }
    bases.push(unwrapped.to_string());
    if let Some(rest) = unwrapped.strip_prefix("file://") {
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        if let Some(decoded) = rest.starts_with('/').then(|| crate::confine::percent_decode(rest)).flatten() {
            bases.push(decoded);
        }
    }
    let mut out: Vec<String> = Vec::new();
    let mut add = |spelling: String| {
        if !spelling.is_empty() && !out.contains(&spelling) {
            out.push(spelling);
        }
    };
    for base in bases {
        add(base.clone());
        let plain: String = base.chars().map(|ch| if UNICODE_SPACES.contains(&ch) { ' ' } else { ch }).collect();
        let screenshot = plain.replace(" AM.", "\u{202F}AM.").replace(" PM.", "\u{202F}PM.");
        let curly = plain.replace('\'', "\u{2019}");
        let both = screenshot.replace('\'', "\u{2019}");
        for spelling in [plain, screenshot, curly, both] {
            add(spelling);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// A path the model wrote, unchecked: `~` is the home folder, anything relative is under `cwd`.
pub fn join(cwd: &Path, raw: &str) -> PathBuf {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix('~').filter(|rest| rest.is_empty() || rest.starts_with('/'))
        && let Some(home) = std::env::var_os("HOME")
    {
        return Path::new(&home).join(rest.trim_start_matches('/'));
    }
    cwd.join(raw)
}

/// A path as the model should see it: relative to `base` when it is inside it.
pub fn display(path: &Path, base: &Path) -> String {
    path.strip_prefix(base).unwrap_or(path).display().to_string()
}

/// Files with a NUL byte near the start are treated as binary and never shown as text.
pub fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8_192).any(|byte| *byte == 0)
}

/// Writes `bytes` to `path` via a sibling temporary file, fsyncing the temp file and atomically
/// renaming it into place so a crash or full disk mid-write never leaves `path` half-written.
/// Preserves an existing file's permissions and follows existing symlinks rather than replacing
/// them.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::{
        io::Write,
        sync::atomic::{AtomicU64, Ordering},
    };
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let target = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
        _ => path.to_path_buf(),
    };
    let existing_perms = std::fs::metadata(&target).ok().map(|meta| meta.permissions());
    let parent = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let file_name = target.file_name().and_then(|name| name.to_str()).unwrap_or("file");
    let pid = std::process::id();

    let (temp_path, mut file) = loop {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.wacktmp-{pid}-{seq}"));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };

    let write_result = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        if let Some(perms) = existing_perms {
            file.set_permissions(perms)?;
        }
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temp_path, &target) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Cuts a string to at most `max` bytes without splitting a character.
pub fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The end of `text` that fits a tool result, and whether anything was left out.
pub fn tail(text: &str) -> (&str, bool) {
    let mut start = text.len();
    let mut lines = 0;
    for (index, _) in text.rmatch_indices('\n') {
        // The newline that ends the text does not start a line.
        if index + 1 == text.len() {
            continue;
        }
        if lines + 1 >= MAX_LINES || text.len() - (index + 1) > MAX_BYTES {
            break;
        }
        lines += 1;
        start = index + 1;
    }
    if lines + 1 < MAX_LINES && text.len() <= MAX_BYTES {
        return (text, false);
    }
    if start == text.len() {
        // One enormous last line: keep its end.
        let mut from = text.len() - MAX_BYTES.min(text.len());
        while !text.is_char_boundary(from) {
            from += 1;
        }
        return (&text[from..], from > 0);
    }
    (&text[start..], start > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_home_and_absolute_paths() {
        let cwd = Path::new("/work/app");
        assert_eq!(join(cwd, "src/main.rs"), Path::new("/work/app/src/main.rs"));
        assert_eq!(join(cwd, "/etc/hosts"), Path::new("/etc/hosts"));
        assert_eq!(join(cwd, "~name"), Path::new("/work/app/~name"));
        if let Some(home) = std::env::var_os("HOME") {
            assert_eq!(join(cwd, "~/notes.md"), Path::new(&home).join("notes.md"));
        }
    }

    #[test]
    fn spellings_put_the_path_as_written_first() {
        assert_eq!(spellings(" src/a.rs "), ["src/a.rs"]);
        assert_eq!(spellings("@src/a.rs"), ["@src/a.rs", "src/a.rs"]);
        assert_eq!(spellings("@\"my notes.md\""), ["@\"my notes.md\"", "my notes.md"]);
        assert_eq!(spellings("file:///tmp/a%20b.txt"), ["file:///tmp/a%20b.txt", "/tmp/a b.txt"]);
        let shot = spellings("Screenshot 2026-11-30 at 10.15.32 AM.png");
        assert!(shot.contains(&"Screenshot 2026-11-30 at 10.15.32\u{202F}AM.png".to_string()));
        assert!(spellings("Capture d'écran.png").contains(&"Capture d\u{2019}écran.png".to_string()));
        assert!(spellings("a\u{00A0}b.txt").contains(&"a b.txt".to_string()));
    }

    #[test]
    fn resolves_what_models_copy_from_mentions_and_macos_names() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "").unwrap();
        std::fs::write(root.join("my notes.md"), "").unwrap();
        std::fs::write(root.join("@handle.md"), "").unwrap();
        let shot = "Screenshot 2026-11-30 at 10.15.32\u{202F}AM.png";
        std::fs::write(root.join(shot), "").unwrap();
        let context = ToolContext::detached(root.to_path_buf());
        let resolved = |raw: &str| resolve(&context, "read", raw).unwrap();

        assert_eq!(resolved("@src/a.rs"), root.join("src/a.rs"));
        assert_eq!(resolved("@\"my notes.md\""), root.join("my notes.md"));
        assert_eq!(resolved("@handle.md"), root.join("@handle.md"), "a real name with an @ is kept");
        assert_eq!(resolved("Screenshot 2026-11-30 at 10.15.32 AM.png"), root.join(shot));
        // A file still to be written goes where its folder is.
        assert_eq!(resolve(&context, "write", "@src/new.rs").unwrap(), root.join("src/new.rs"));
        assert_eq!(resolve(&context, "write", "deep/new.rs").unwrap(), root.join("deep/new.rs"));
    }

    #[test]
    fn a_confined_run_checks_every_spelling() {
        let base = tempfile::tempdir().unwrap();
        let scratch = base.path().canonicalize().unwrap().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        std::fs::write(scratch.join("a.md"), "").unwrap();
        std::fs::write(base.path().join("secret.md"), "").unwrap();
        let mut context = ToolContext::detached(scratch.clone());
        context.confine = Some(scratch.clone());
        assert_eq!(resolve(&context, "read", "@a.md").unwrap(), scratch.join("a.md"));
        assert!(resolve(&context, "read", "@../secret.md").is_err());
    }

    #[test]
    fn the_tail_keeps_whole_lines_from_the_end() {
        assert_eq!(tail("a\nb\n"), ("a\nb\n", false));
        let many: String = (0..5_000).map(|line| format!("line {line}\n")).collect();
        let (kept, cut) = tail(&many);
        assert!(cut);
        assert!(kept.ends_with("line 4999\n"));
        assert!(kept.lines().count() <= MAX_LINES && kept.len() <= MAX_BYTES);
        assert!(kept.starts_with("line "));

        let wide = "é".repeat(MAX_BYTES);
        let (kept, cut) = tail(&wide);
        assert!(cut && kept.len() <= MAX_BYTES);
    }

    #[test]
    fn cutting_never_splits_a_character() {
        assert_eq!(cut("héllo", 2), "h");
        assert_eq!(cut("héllo", 3), "hé");
    }

    #[test]
    fn write_atomic_preserves_permissions_follows_symlinks_and_leaves_no_temps() {
        use std::os::unix::fs::PermissionsExt;

        let folder = tempfile::tempdir().unwrap();
        let script = folder.path().join("run.sh");
        std::fs::write(&script, "#!/bin/sh\necho old\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        write_atomic(&script, b"#!/bin/sh\necho new\n").unwrap();
        assert_eq!(std::fs::read_to_string(&script).unwrap(), "#!/bin/sh\necho new\n");
        assert_eq!(std::fs::metadata(&script).unwrap().permissions().mode() & 0o777, 0o755);

        // Following a symlink updates its target in place without replacing the symlink.
        let link = folder.path().join("run-link.sh");
        std::os::unix::fs::symlink(&script, &link).unwrap();
        write_atomic(&link, b"#!/bin/sh\necho linked\n").unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&script).unwrap(), "#!/bin/sh\necho linked\n");
        assert_eq!(std::fs::metadata(&script).unwrap().permissions().mode() & 0o777, 0o755);

        // No leftover temp files remain in the directory.
        let leftovers: Vec<_> = std::fs::read_dir(folder.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".wacktmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }
}
