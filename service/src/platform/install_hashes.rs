//! Setup records paths relative to the app, so moving it doesn't change the record.

use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    NoRecord,
    Files(Vec<String>),
}

impl Failure {
    pub(super) fn exit_code(&self) -> i32 {
        match self {
            Self::Files(_) => 28,
            Self::NoRecord => 29,
        }
    }
}

/// Reads only named files. Keeping the readers in the result lets Windows hold
/// the same read handles until the last tool has finished.
pub(super) fn verify<R: Read>(
    record: Option<&str>,
    required: &[&str],
    mut open: impl FnMut(&str) -> io::Result<R>,
) -> Result<BTreeMap<String, R>, Failure> {
    let record = record.ok_or(Failure::NoRecord)?;
    let mut missing: BTreeSet<_> = required
        .iter()
        .map(|path| path.to_ascii_lowercase())
        .collect();
    let mut files = BTreeMap::new();
    let mut problems = Vec::new();
    for line in record.lines() {
        let Some((hash, path)) = line.split_once(' ') else {
            problems.push(format!("Invalid hash record line: {line}"));
            continue;
        };
        let mut parts = path.split('\\');
        if hash.len() != 64
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            || !matches!(parts.next(), Some("scripts" | "driver"))
            || !path.contains('\\')
            || !parts.all(|p| {
                !p.is_empty()
                    && !p.ends_with(['.', ' '])
                    && !p.contains(['/', ':', '\0'])
                    && !p.chars().any(char::is_control)
            })
        {
            problems.push(format!("Invalid hash record for {path}"));
            continue;
        }
        let key = path.to_ascii_lowercase();
        missing.remove(&key);
        if files.contains_key(&key) {
            problems.push(format!("Duplicate hash record for {path}"));
            continue;
        }
        let mut reader = match open(path) {
            Ok(reader) => reader,
            Err(e) => {
                problems.push(format!("{path}: {e}"));
                continue;
            }
        };
        let mut digest = Sha256::new();
        match io::copy(&mut reader, &mut digest) {
            Ok(_) if format!("{:x}", digest.finalize()).eq_ignore_ascii_case(hash) => {}
            Ok(_) => problems.push(format!("{path}: SHA-256 differs")),
            Err(e) => problems.push(format!("{path}: {e}")),
        }
        files.insert(key, reader);
    }
    for path in missing {
        problems.push(format!("{path}: missing from Setup's record"));
    }
    if record.is_empty() {
        problems.push("Setup's hash record is empty".to_owned());
    }
    if problems.is_empty() && !files.is_empty() {
        Ok(files)
    } else {
        Err(Failure::Files(problems))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn checks_each_recorded_file_and_keeps_its_reader() {
        let record = format!(
            "{ABC} scripts\\a.ps1\r\n{} driver\\b.sys\r\n",
            ABC.to_uppercase()
        );
        let mut opened = Vec::new();
        let files = verify(Some(&record), &[r"scripts\a.ps1"], |path| {
            opened.push(path.to_owned());
            Ok(&b"abc"[..])
        })
        .unwrap();
        assert_eq!(opened, [r"scripts\a.ps1", r"driver\b.sys"]);
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn reports_changed_missing_and_unrecorded_dependencies_together() {
        let record = format!("{ABC} scripts\\a.ps1\n{ABC} driver\\b.sys");
        let err = verify(Some(&record), &[r"scripts\shared.ps1"], |path| {
            if path == r"driver\b.sys" {
                Err(io::Error::from(io::ErrorKind::NotFound))
            } else {
                Ok(&b"abcd"[..])
            }
        })
        .unwrap_err();
        assert_eq!(err.exit_code(), 28);
        let Failure::Files(names) = err else { panic!() };
        assert_eq!(names.len(), 3);
        for (name, path) in
            names
                .iter()
                .zip([r"scripts\a.ps1", r"driver\b.sys", r"scripts\shared.ps1"])
        {
            assert!(name.starts_with(path));
        }
    }

    #[test]
    fn absent_record_is_distinct_from_an_invalid_record() {
        let never = |_: &str| -> io::Result<&[u8]> { panic!("unexpected open") };
        assert_eq!(verify(None, &[], never).unwrap_err().exit_code(), 29);
        for line in [
            "",
            "broken",
            &format!("{ABC} scripts\\..\\a"),
            &format!("{ABC} driver\\C:\\x"),
        ] {
            assert_eq!(verify(Some(line), &[], never).unwrap_err().exit_code(), 28);
        }
    }
}
