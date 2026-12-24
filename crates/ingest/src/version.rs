//! The version of the program and the commit it was built from. The number
//! is the workspace's, and `build.rs` finds the commit.

/// The version of the program.
pub const NUMBER: &str = env!("CARGO_PKG_VERSION");

/// `satoscope <number> (<commit>)`. The commit ends in `-dirty` if the code
/// built differs from it, and reads `unknown commit` in a copy of the source
/// without its repository.
pub const LINE: &str = concat!(
    "satoscope ",
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("SATOSCOPE_COMMIT"),
    ")"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_names_the_number_and_a_commit() {
        let commit = LINE
            .strip_prefix(&format!("satoscope {NUMBER} ("))
            .and_then(|rest| rest.strip_suffix(')'))
            .expect(LINE);
        if commit != "unknown commit" {
            let hash = commit.strip_suffix("-dirty").unwrap_or(commit);
            assert!(hash.len() >= 12, "{LINE}");
            assert!(hash.bytes().all(|byte| byte.is_ascii_hexdigit()), "{LINE}");
        }
    }
}
