//! Whether inline assembly for x86 mixes the two forms of vector instructions: docs/interfaces/state.md, section 3.

use std::fs;
use std::io;
use std::path::Path;

/// Every instruction in the crates' sources with a vector register and no VEX prefix that no `vzeroupper` comes
/// before in its block, a line each.
pub(crate) fn problems(root: &Path) -> io::Result<Vec<String>> {
    let mut problems = Vec::new();
    let mut open = Vec::new();
    for package in fs::read_dir(root.join("crates"))? {
        open.push(package?.path().join("src"));
    }
    while let Some(path) = open.pop() {
        if path.is_dir() {
            for entry in fs::read_dir(&path)? {
                open.push(entry?.path());
            }
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            let shown = path.strip_prefix(root).unwrap_or(&path).display();
            for (line, instruction) in mixed(&fs::read_to_string(&path)?) {
                problems.push(format!(
                    "{shown}:{line}: `{instruction}` has no VEX prefix, and no vzeroupper comes before it"
                ));
            }
        }
    }
    problems.sort();
    Ok(problems)
}

/// Those of one file, with the numbers of their lines.
fn mixed(source: &str) -> Vec<(usize, &str)> {
    let mut found = Vec::new();
    // `None` before the first block.
    let mut is_clear = None;
    for (line, number) in source.lines().zip(1..) {
        if line.contains("asm!(") {
            is_clear = Some(false);
        }
        if is_clear.is_none() || line.trim_start().starts_with("//") {
            continue;
        }
        // What is between quotes is every other part.
        for text in line.split('"').skip(1).step_by(2) {
            let name = text.split([' ', ';']).next().unwrap_or_default();
            if name == "vzeroupper" {
                is_clear = Some(true);
            } else if text.contains("ymm") {
                is_clear = Some(false);
            } else if is_clear == Some(false) && is_legacy(name, text) {
                found.push((number, text));
            }
        }
    }
    found
}

/// Whether this instruction, whose name is `name`, has a vector register and is not of the form of VEX or EVEX.
fn is_legacy(name: &str, text: &str) -> bool {
    let is_whole = text.len() > name.len();
    is_whole && !name.starts_with('v') && text.replace("xmmword", "").contains("xmm")
}

#[cfg(test)]
mod tests {
    use super::mixed;

    #[test]
    fn a_legacy_form_is_found_unless_the_upper_halves_were_cleared_before_it() {
        let source = r#"
            asm!("vmovaps xmm1, [rax]", "movaps [rcx], xmm1", out("xmm1") _);
            // "movaps xmm1, xmm2"
            naked_asm!(
                "vzeroupper",
                "movdqa xmm8, [rip + {SWAP}]",
                "vpxor ymm0, ymm0, ymm0",
                "paddd xmm1, xmm2",
            );
            asm!("pxor xmm3, xmm3");
        "#;
        let found = [
            (2, "movaps [rcx], xmm1"),
            (8, "paddd xmm1, xmm2"),
            (10, "pxor xmm3, xmm3"),
        ];
        assert_eq!(mixed(source), found);
    }
}
