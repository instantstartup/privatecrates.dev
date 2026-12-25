//! Where the verifier keeps its state: outside the checkout it verifies, where a commit could otherwise mark versions
//! as verified already.

use std::path::{Component, Path, PathBuf};

use privatecrates_common::verifier::STATE_FILE;

use crate::VerifyError;

/// The state file to read and write: `arg` (`--state`) when given, else [`STATE_FILE`] in `runner_temp` (GitHub
/// Actions' `RUNNER_TEMP`), else none, when every version is checked and nothing is saved. Relative paths are taken
/// from `cwd`. A state file inside `clone` is refused.
pub fn state_path(
    arg: Option<&Path>,
    runner_temp: Option<&Path>,
    clone: &Path,
    cwd: &Path,
) -> Result<Option<PathBuf>, VerifyError> {
    let Some(state) = arg
        .map(Path::to_path_buf)
        .or_else(|| runner_temp.map(|t| t.join(STATE_FILE)))
    else {
        return Ok(None);
    };
    let (absolute_state, absolute_clone) = (absolute(&state, cwd), absolute(clone, cwd));
    if absolute_state.starts_with(&absolute_clone) {
        return Err(VerifyError::StateInClone {
            state: absolute_state,
            clone: absolute_clone,
        });
    }
    Ok(Some(state))
}

/// `path` from `cwd`, with `.` and `..` resolved lexically: the state file need not exist yet.
fn absolute(path: &Path, cwd: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in cwd.join(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_path_is_outside_the_clone() {
        let cwd = Path::new("/work/repo");
        // (--state, RUNNER_TEMP, --clone, the state file, or `None` when refused)
        type Row = (
            Option<&'static str>,
            Option<&'static str>,
            &'static str,
            Option<Option<&'static str>>,
        );
        let rows: [Row; 9] = [
            (Some(".privatecrates-verify.json"), None, ".", None),
            (
                Some("/tmp/x.json"),
                None,
                "/work/repo",
                Some(Some("/tmp/x.json")),
            ),
            (Some("/work/repo/sub/../x.json"), None, "/work/repo", None),
            (
                Some("/work/repo2/x.json"),
                None,
                "/work/repo",
                Some(Some("/work/repo2/x.json")),
            ),
            (Some("../x.json"), None, ".", Some(Some("../x.json"))),
            (
                Some("/tmp/x.json"),
                Some("/work/repo"),
                ".",
                Some(Some("/tmp/x.json")),
            ),
            (
                None,
                Some("/runner/tmp"),
                ".",
                Some(Some("/runner/tmp/privatecrates-verify.json")),
            ),
            (None, None, ".", Some(None)),
            (None, Some("/work/repo/tmp"), "/work/repo", None),
        ];
        for (arg, runner_temp, clone, expected) in rows {
            let got = state_path(
                arg.map(Path::new),
                runner_temp.map(Path::new),
                Path::new(clone),
                cwd,
            );
            let got = match got {
                Ok(path) => Some(path),
                Err(VerifyError::StateInClone { .. }) => None,
                Err(e) => panic!("{arg:?}: {e}"),
            };
            let expected = expected.map(|path| path.map(PathBuf::from));
            assert_eq!(
                got, expected,
                "--state {arg:?}, RUNNER_TEMP {runner_temp:?}, --clone {clone}"
            );
        }
    }
}
