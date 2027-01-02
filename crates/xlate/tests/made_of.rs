//! That the translation file goes by all that a unit is made by.

use std::collections::BTreeSet;
use std::error::Error;
use std::process::Command;

use state::{Features, Plan};
use xlate::Maker;

/// What cargo builds a crate of, by its own word.
fn built_of(name: &str) -> Result<BTreeSet<String>, Box<dyn Error>> {
    let args = ["tree", "--offline", "--target=all", "--edges=normal,build"];
    let tree = Command::new(env!("CARGO"))
        .args(args)
        .args(["--prefix=none", "--package", name])
        .output()?;
    let text = String::from_utf8(tree.stdout)?;
    let error = String::from_utf8_lossy(&tree.stderr).into_owned();
    assert!(tree.status.success(), "{error}");
    let names = text.lines().filter_map(|line| line.split(' ').next());
    Ok(names
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect())
}

#[test]
fn the_number_is_of_all_crates_that_cargo_builds_these_of_and_of_no_other() {
    for (name, said) in [
        ("xlate", xlate::MADE_OF_CRATES),
        ("image", image::MADE_OF_CRATES),
    ] {
        let said: BTreeSet<String> = said.iter().map(|&name| name.to_owned()).collect();
        assert_eq!(said, built_of(name).unwrap());
        // What places units and runs them has no say in them: docs/interfaces/README.md, section 2.
        for other in ["cache", "runtime", "mmu", "by-hand", "monitor"] {
            assert!(!said.contains(other), "{name} depends on {other}");
        }
    }
}

/// The build script refuses one that it sees having any, and cargo reads the manifests in another way than it does.
#[test]
fn none_of_the_others_has_features() {
    let args = [
        "tree",
        "--offline",
        "--workspace",
        "--all-features",
        "--target=all",
    ];
    let tree = Command::new(env!("CARGO"))
        .args(args)
        .args(["--prefix=none", "--format={p}|{f}"])
        .output()
        .unwrap();
    assert!(tree.status.success());
    let text = String::from_utf8(tree.stdout).unwrap();
    let with: BTreeSet<&str> = (text.lines())
        .filter_map(|line| line.split_once('|'))
        .filter(|(_, features)| !features.trim_end_matches("(*)").trim().is_empty())
        .filter_map(|(package, _)| package.split(' ').next())
        .collect();
    assert!(with.contains("xlate"), "it has one");
    for (name, crates) in [
        ("xlate", xlate::MADE_OF_CRATES),
        ("image", image::MADE_OF_CRATES),
    ] {
        let others = crates.iter().filter(|other| **other != name);
        let others: Vec<_> = others.filter(|other| with.contains(**other)).collect();
        assert!(others.is_empty(), "{name} is made of {others:?}");
    }
}

#[test]
fn each_part_of_the_plan_counts() {
    let made_by = |plan: Plan| Maker::new(plan).made_by();
    let plan = Plan::new(Features::default());
    let one = made_by(plan.clone());
    assert_eq!(one, made_by(plan.clone()));
    let mut other = plan.clone();
    other.features = Features::SHA;
    assert_ne!(one.cpu, made_by(other).cpu);
    let mut other = plan.clone();
    other.id += 1;
    assert_ne!(one.settings, made_by(other).settings);
    let mut other = plan.clone();
    other.general[0].1 ^= 1;
    assert_ne!(one.settings, made_by(other).settings);
    let mut other = plan;
    other.map.x.swap(0, 1);
    assert_ne!(one.settings, made_by(other).settings);
}
