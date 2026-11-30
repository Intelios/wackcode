//! Walking a project the way a developer expects: `.gitignore` is respected (in a folder that is
//! not a Git repository too, as the tools' descriptions promise), dotfiles are included, symlinks
//! are never followed (preserving Chat scratchpad confinement), and `.git` itself is skipped.

use std::path::Path;

use ignore::{WalkBuilder, WalkParallel};

pub fn walk_parallel(root: &Path) -> WalkParallel {
    let threads = std::thread::available_parallelism().map_or(4, |count| count.get()).clamp(1, 8);
    WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .follow_links(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .threads(threads)
        .build_parallel()
}
