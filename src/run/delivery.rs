use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::output::{Delivery, DeliveryError, DeliveryProblem};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    files: Vec<String>,
}

pub struct Expected {
    cwd: PathBuf,
    files: Vec<ExpectedFile>,
}

struct ExpectedFile {
    path: String,
    before: Option<Fingerprint>,
}

#[derive(PartialEq, Eq)]
struct Fingerprint {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
}

pub fn read_manifest(value: &OsStr) -> Result<Vec<String>, String> {
    match value.to_str().filter(|text| is_object(text)) {
        Some(inline) => parse(inline).map_err(|error| format!("--expect: {error}")),
        None => {
            let path = Path::new(value);
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("--expect: cannot read {}: {error}", path.display()))?;
            parse(&text).map_err(|error| format!("--expect {}: {error}", path.display()))
        }
    }
}

fn is_object(text: &str) -> bool {
    text.trim_start().starts_with('{')
}

fn parse(text: &str) -> Result<Vec<String>, String> {
    if !is_object(text) {
        return Err(r#"expected a JSON object such as {"files":["a.md"]}"#.to_string());
    }
    let manifest: Manifest = serde_json::from_str(text).map_err(|error| error.to_string())?;
    if manifest.files.is_empty() {
        return Err("files is empty".to_string());
    }
    let mut seen = HashSet::new();
    let mut files = Vec::new();
    for file in manifest.files {
        if seen.insert(relative(&file)?) {
            files.push(file);
        }
    }
    Ok(files)
}

fn relative(file: &str) -> Result<PathBuf, String> {
    let mut path = PathBuf::new();
    for component in Path::new(file).components() {
        match component {
            Component::Normal(name) => path.push(name),
            Component::CurDir => {}
            _ => {
                return Err(format!(
                    "{file:?} must be a path inside the working directory, relative and without .."
                ));
            }
        }
    }
    if path.as_os_str().is_empty() {
        return Err(format!("{file:?} does not name a file"));
    }
    Ok(path)
}

pub fn reject_own_outputs(
    cwd: &Path,
    files: &[String],
    outputs: &[(&str, &Option<PathBuf>)],
) -> Result<(), String> {
    for (option, path) in outputs {
        let Some(output) = path.as_deref().and_then(location) else {
            continue;
        };
        let taken = |file: &&String| location(&cwd.join(file)).as_ref() == Some(&output);
        if let Some(file) = files.iter().find(taken) {
            return Err(format!(
                "--expect: {file:?} is the file agentrun writes for {option}"
            ));
        }
    }
    Ok(())
}

pub fn reject_shared_output(raw: &Path, event_log: &Path) -> Result<(), String> {
    let same = match (raw.metadata(), event_log.metadata()) {
        (Ok(raw), Ok(event_log)) => {
            raw.is_file() && (raw.dev(), raw.ino()) == (event_log.dev(), event_log.ino())
        }
        _ => location(raw).is_some_and(|raw| location(event_log) == Some(raw)),
    };
    if same {
        return Err("--raw and --event-log name the same file".to_string());
    }
    Ok(())
}

fn location(path: &Path) -> Option<PathBuf> {
    let path = std::path::absolute(path).ok()?;
    std::fs::canonicalize(&path).ok().or_else(|| {
        let parent = std::fs::canonicalize(path.parent()?).ok()?;
        Some(parent.join(path.file_name()?))
    })
}

impl Expected {
    pub fn before_run(cwd: &Path, files: &[String]) -> Expected {
        Expected {
            cwd: cwd.to_path_buf(),
            files: files
                .iter()
                .map(|path| ExpectedFile {
                    path: path.clone(),
                    before: delivered(cwd, path).ok(),
                })
                .collect(),
        }
    }

    pub fn check(&self) -> Delivery {
        let mut errors = Vec::new();
        let mut unchanged = Vec::new();
        for file in &self.files {
            match delivered(&self.cwd, &file.path) {
                Ok(now) if file.before.as_ref() == Some(&now) => unchanged.push(file.path.clone()),
                Ok(_) => {}
                Err(reason) => errors.push(DeliveryError {
                    path: file.path.clone(),
                    reason,
                }),
            }
        }
        Delivery::new(self.files.len(), errors, unchanged)
    }
}

fn delivered(cwd: &Path, file: &str) -> Result<Fingerprint, DeliveryProblem> {
    let path = std::fs::canonicalize(cwd.join(file)).map_err(|error| match error.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory => DeliveryProblem::Missing,
        _ => DeliveryProblem::Unreadable,
    })?;
    if !path.starts_with(cwd) {
        return Err(DeliveryProblem::Outside);
    }
    let metadata = std::fs::metadata(&path).map_err(|_| DeliveryProblem::Unreadable)?;
    if !metadata.is_file() {
        return Err(DeliveryProblem::NotAFile);
    }
    if metadata.len() == 0 {
        return Err(DeliveryProblem::Empty);
    }
    File::open(&path).map_err(|_| DeliveryProblem::Unreadable)?;
    Ok(Fingerprint {
        device: metadata.dev(),
        inode: metadata.ino(),
        size: metadata.len(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn manifest_is_the_same_inline_and_from_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("expect.json");
        let text = "\n {\"files\": [\"notes/a.md\", \"./notes//a.md\", \"b.md\"]}\n";
        std::fs::write(&path, text).unwrap();
        let files = vec!["notes/a.md".to_string(), "b.md".to_string()];
        assert_eq!(read_manifest(OsStr::new(text)), Ok(files.clone()));
        assert_eq!(read_manifest(path.as_os_str()), Ok(files));
    }

    #[test]
    fn invalid_manifests_are_rejected() {
        let cases = [
            ("{", "EOF"),
            (r#"{"file":["a"]}"#, "unknown field `file`"),
            (r#"{"files":["a"],"x":1}"#, "unknown field `x`"),
            ("{}", "missing field `files`"),
            (r#"{"files":"a"}"#, "invalid type"),
            (r#"{"files":[1]}"#, "invalid type"),
            (r#"{"files":[]}"#, "files is empty"),
            (r#"{"files":[""]}"#, "does not name a file"),
            (r#"{"files":["."]}"#, "does not name a file"),
            (
                r#"{"files":["/etc/passwd"]}"#,
                "inside the working directory",
            ),
            (r#"{"files":["a/../../b"]}"#, "inside the working directory"),
        ];
        for (text, expected) in cases {
            let error = read_manifest(OsStr::new(text)).unwrap_err();
            assert!(error.starts_with("--expect: "), "{error}");
            assert!(error.contains(expected), "{text}: {error}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("list.json");
        let error = read_manifest(path.as_os_str()).unwrap_err();
        assert!(error.contains("cannot read"), "{error}");
        std::fs::write(&path, r#"[["a.md"]]"#).unwrap();
        let error = read_manifest(path.as_os_str()).unwrap_err();
        assert!(error.contains("expected a JSON object"), "{error}");
    }

    #[test]
    fn check_names_the_reason_of_each_file_and_the_unchanged_ones() {
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        let cwd = root.join("work");
        std::fs::create_dir_all(cwd.join("dir")).unwrap();
        std::fs::write(root.join("secret"), "s").unwrap();
        symlink(root.join("secret"), cwd.join("leak")).unwrap();
        for old in ["old", "rewritten"] {
            std::fs::write(cwd.join(old), "x").unwrap();
        }
        let files = [
            "old",
            "rewritten",
            "new",
            "link",
            "gone",
            "old/below",
            "blank",
            "dir",
            "leak",
        ]
        .map(str::to_string);
        let expected = Expected::before_run(&cwd, &files);
        std::fs::write(cwd.join("rewritten"), "longer").unwrap();
        std::fs::write(cwd.join("new"), "n").unwrap();
        std::fs::write(cwd.join("blank"), "").unwrap();
        symlink("new", cwd.join("link")).unwrap();
        let delivery = expected.check();
        assert_eq!((delivery.expected, delivery.ready), (9, 4));
        assert_eq!(delivery.unchanged, ["old"]);
        let errors: Vec<_> = delivery
            .errors
            .iter()
            .map(|error| (error.path.as_str(), error.reason))
            .collect();
        assert_eq!(
            errors,
            [
                ("gone", DeliveryProblem::Missing),
                ("old/below", DeliveryProblem::Missing),
                ("blank", DeliveryProblem::Empty),
                ("dir", DeliveryProblem::NotAFile),
                ("leak", DeliveryProblem::Outside),
            ]
        );
    }
}
