use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use wack_agent::{Loading, Tool, ToolContext, ToolOutput, ToolSpec};

use crate::text::{parse, resolve, write_atomic};

pub struct Write;

#[derive(Deserialize)]
struct Input {
    #[serde(alias = "file_path")]
    path: String,
    content: String,
}

#[async_trait]
impl Tool for Write {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".into(),
            description: "Writes a file, creating it and any missing folders, or replacing it entirely if it exists. To change part of an existing file, use edit instead.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "The file to write, absolute or relative to the working directory." },
                    "content": { "type": "string", "description": "The file's whole new content." }
                },
                "required": ["path", "content"]
            }),
            loading: Loading::Always,
            parallel_safe: false,
            hint: "create a file or replace one entirely".into(),
            guidelines: Vec::new(),
            ends_run: false,
            together: false,
        }
    }

    async fn run(&self, input: Value, context: &ToolContext<'_>) -> Result<ToolOutput, String> {
        let input: Input = parse(input)?;
        let path = resolve(context, "write", &input.path)?;
        // Written under the file's lock (`lock.rs`), by the blocking task that holds it.
        let guard = crate::lock::hold(&path).await;
        let (shown, content) = (input.path.clone(), input.content.clone());
        let (existed, old) = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            if let Some(folder) = path.parent() {
                std::fs::create_dir_all(folder).map_err(|error| format!("Could not create the folder for {shown}: {error}."))?;
            }
            let existed = path.exists();
            // What it replaces, so the result can say what changed: the transcript and the turn's
            // Changes card read these counts, and a whole file counted as added disagreed with Git.
            let old = if existed { std::fs::read_to_string(&path).ok() } else { None };
            write_atomic(&path, content.as_bytes()).map_err(|error| format!("Could not write {shown}: {error}."))?;
            Ok::<_, String>((existed, old))
        })
        .await
        .map_err(|error| format!("The write failed: {error}."))??;
        let lines = input.content.lines().count();
        let noun = if lines == 1 { "line" } else { "lines" };
        Ok(match (existed, old) {
            (false, _) => format!("Created {} ({lines} {noun}).", input.path),
            (true, Some(old)) => {
                let (added, removed) = line_changes(&old, &input.content);
                format!("Replaced {} ({lines} {noun}, +{added} −{removed}).", input.path)
            }
            (true, None) => format!("Replaced {} ({lines} {noun}).", input.path),
        }
        .into())
    }
}

/// How many lines `new` adds to `old` and removes from it: the lines outside their longest
/// common subsequence. A change too big to compare line by line counts its whole middle.
pub fn line_changes(old: &str, new: &str) -> (usize, usize) {
    crate::diff::line_changes(old, new)
}

#[cfg(test)]
mod tests {

    use super::*;

    #[tokio::test]
    async fn creates_folders_and_replaces_files() {
        let folder = tempfile::tempdir().unwrap();
        let context = ToolContext::detached(folder.path().to_path_buf());
        let created = Write.run(json!({ "path": "src/deep/a.rs", "content": "one\ntwo\n" }), &context).await.unwrap().text;
        assert_eq!(created, "Created src/deep/a.rs (2 lines).");
        let replaced = Write.run(json!({ "path": "src/deep/a.rs", "content": "one\nthree\n" }), &context).await.unwrap().text;
        assert_eq!(replaced, "Replaced src/deep/a.rs (2 lines, +1 −1).");
        assert_eq!(std::fs::read_to_string(folder.path().join("src/deep/a.rs")).unwrap(), "one\nthree\n");
    }

    #[test]
    fn counts_what_a_replacement_changed() {
        assert_eq!(line_changes("a\nb\nc\n", "a\nb\nc\n"), (0, 0));
        assert_eq!(line_changes("a\nb\nc", "a\nx\nc\nd"), (2, 1));
        // Moved lines inside a changed middle are not counted twice.
        assert_eq!(line_changes("h\n1\n2\n3\nt", "h\n0\n1\n2\n3\n4\nt"), (2, 0));
        assert_eq!(line_changes("", "a\nb"), (2, 0));
    }
}
