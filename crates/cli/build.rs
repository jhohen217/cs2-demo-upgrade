fn main() {
	#[cfg(windows)]
	{
		// `winresource` populates ProductName, FileDescription, and version fields from Cargo.toml.
		let mut res = winresource::WindowsResource::new();
		res.set("ProductName", "VersionUpgrade");
		res.set("OriginalFilename", "VersionUpgrade.exe");
		res.set("LegalCopyright", "Copyright (C) 2026 ChetdeJong (GPLv3+)");
		if let Err(err) = res.compile() {
			panic!("winresource failed: {err}");
		}
	}
}
