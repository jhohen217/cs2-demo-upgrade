use std::{fs, path::Path, process::Command};

fn run(dir: &Path, args: &[&str]) -> std::process::Output {
	Command::new(env!("CARGO_BIN_EXE_VersionUpgrade"))
		.current_dir(dir)
		.args(args)
		.stdin(std::process::Stdio::null())
		.output()
		.unwrap()
}

#[test]
fn failed_conversion_does_not_replace_existing_output() {
	let temp = tempfile::tempdir().unwrap();
	let dir = temp.path();
	fs::write(dir.join("invalid.dem"), b"broken").unwrap();
	fs::write(dir.join("saved.dem"), b"previous clip").unwrap();
	for args in [
		vec!["invalid.dem", "--force", "--verify", "-o", "saved.dem"],
		vec![
			"trim",
			"invalid.dem",
			"--round",
			"1",
			"--upgrade",
			"--force",
			"-o",
			"saved.dem",
		],
	] {
		assert!(!run(dir, &args).status.success());
		assert_eq!(fs::read(dir.join("saved.dem")).unwrap(), b"previous clip");
		assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
	}
}

#[test]
#[ignore = "set CS2_LEGACY_DEMO and CS2_LEGACY_ROUND to an absolute path and live match round"]
fn real_trim_upgrade_and_readback() {
	let temp = tempfile::tempdir().unwrap();
	let dir = temp.path();
	let source = std::env::var("CS2_LEGACY_DEMO").unwrap();
	let round = std::env::var("CS2_LEGACY_ROUND").unwrap();
	let ok = |args: &[&str]| {
		let out = run(dir, args);
		assert!(
			out.status.success(),
			"{args:?} failed: {}",
			String::from_utf8_lossy(&out.stderr)
		);
	};
	ok(&["trim", &source, "--round", &round, "-o", "raw.dem"]);
	ok(&[
		"trim",
		&source,
		"--round",
		&round,
		"--upgrade",
		"-o",
		"joined.dem",
		"--json-report",
		"joined.json",
	]);
	ok(&["raw.dem", "--threads", "1", "--verify", "-o", "serial.dem"]);
	ok(&["raw.dem", "--threads", "8", "--verify", "-o", "parallel.dem"]);
	ok(&["joined.dem", "--verify", "-o", "modern.dem"]);
	ok(&["raw.dem", "--out", "receipt"]);
	let bytes = fs::read(dir.join("joined.dem")).unwrap();
	let report: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("joined.json")).unwrap()).unwrap();
	assert_eq!(report["upgraded"], true);
	assert_eq!(report["parser_checked"], true);
	assert_eq!(report["output_bytes"], bytes.len());
	for (key, from) in [("file_info_offset", 8), ("spawn_groups_offset", 12)] {
		assert_eq!(
			report[key],
			u32::from_le_bytes(bytes[from..from + 4].try_into().unwrap())
		);
	}
	for name in ["serial.dem", "parallel.dem", "modern.dem", "receipt/candidate.dem"] {
		assert!(fs::read(dir.join(name)).unwrap() == bytes, "{name} differed");
	}
}
