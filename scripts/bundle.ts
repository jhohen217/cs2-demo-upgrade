import { mkdir, readdir } from 'node:fs/promises';
import { basename, dirname, join, resolve } from 'node:path';

import { $ } from 'bun';
import { type Zippable, zipSync } from 'fflate';

const TARGET_TRIPLE = 'x86_64-pc-windows-msvc';
const DIST_DIR = 'dist';
const LICENSE_FILE_RE = /^(license|copying|notice|unlicense)/i;

const EXTERNAL_LICENSES = [
	{
		filename: 'demoparser-LICENSE-MIT.txt',
		source: 'https://github.com/LaihoE/demoparser',
		rawUrl: 'https://raw.githubusercontent.com/LaihoE/demoparser/main/LICENSE',
	},
] as const;

interface CargoTarget {
	name: string;
	kind: string[];
}

interface CargoPackage {
	id: string;
	name: string;
	version: string;
	manifest_path: string;
	license_file: string | null;
	targets: CargoTarget[];
}

interface CargoDepKind {
	kind: string | null;
}

interface CargoResolveDep {
	pkg: string;
	dep_kinds: CargoDepKind[];
}

interface CargoResolveNode {
	id: string;
	deps: CargoResolveDep[];
}

interface CargoMetadata {
	packages: CargoPackage[];
	workspace_members: string[];
	workspace_root: string;
	target_directory: string;
	metadata: {
		bundle?: {
			package?: string;
		};
	} | null;
	resolve: {
		nodes: CargoResolveNode[];
	};
}

function collectRuntimeExternalCrates(metadata: CargoMetadata, rootId: string): CargoPackage[] {
	const workspaceMembers = new Set(metadata.workspace_members);
	const packagesById = new Map(metadata.packages.map((pkg) => [pkg.id, pkg]));
	const nodesById = new Map(metadata.resolve.nodes.map((node) => [node.id, node]));

	const visited = new Set<string>();
	const queue = [rootId];
	while (queue.length > 0) {
		const id = queue.shift();
		if (!id || visited.has(id)) continue;
		visited.add(id);

		const node = nodesById.get(id);
		if (!node) continue;
		for (const dep of node.deps) {
			if (dep.dep_kinds.some((k) => k.kind === null)) {
				queue.push(dep.pkg);
			}
		}
	}

	const external: CargoPackage[] = [];
	for (const id of visited) {
		if (workspaceMembers.has(id)) continue;
		const pkg = packagesById.get(id);
		if (pkg) external.push(pkg);
	}

	return external.sort((a, b) => a.name.localeCompare(b.name) || a.version.localeCompare(b.version));
}

async function findCrateLicenseFiles(pkg: CargoPackage): Promise<string[]> {
	const crateDir = dirname(pkg.manifest_path);
	const seen = new Set<string>();
	const files: string[] = [];

	const addIfFile = async (filePath: string) => {
		const abs = resolve(filePath);
		if (seen.has(abs)) return;
		if (await Bun.file(abs).exists()) {
			seen.add(abs);
			files.push(abs);
		}
	};

	const entries = await readdir(crateDir, { withFileTypes: true });
	for (const entry of entries.sort((a, b) => a.name.localeCompare(b.name))) {
		if (entry.isFile() && LICENSE_FILE_RE.test(entry.name)) {
			await addIfFile(join(crateDir, entry.name));
		}
	}

	if (pkg.license_file) {
		await addIfFile(join(crateDir, pkg.license_file));
	}

	return files;
}

async function readBytes(filePath: string): Promise<Uint8Array> {
	return new Uint8Array(await Bun.file(filePath).arrayBuffer());
}

async function main() {
	const forceBuild = Bun.argv.includes('--build');

	const metadata =
		(await $`cargo metadata --format-version 1 --filter-platform ${TARGET_TRIPLE}`.json()) as CargoMetadata;

	const packageName = metadata.metadata?.bundle?.package;
	if (!packageName) {
		throw new Error('Missing [workspace.metadata.bundle] package in Cargo.toml');
	}

	const rootPkg = metadata.packages.find((pkg) => pkg.name === packageName);
	if (!rootPkg) {
		throw new Error(`Package "${packageName}" not found in cargo metadata`);
	}

	const binTarget = rootPkg.targets.find((target) => target.kind.includes('bin'));
	if (!binTarget) {
		throw new Error(`Package "${packageName}" has no binary target`);
	}
	const binaryName = `${binTarget.name}.exe`;

	const binaryPath = join(metadata.target_directory, 'release', binaryName);
	if (forceBuild || !(await Bun.file(binaryPath).exists())) {
		console.log(`Building ${packageName} (release)...`);
		await $`cargo build --release -p ${packageName}`;
	}

	if (!(await Bun.file(binaryPath).exists())) {
		throw new Error(`Release binary not found at ${binaryPath}`);
	}

	const entries: Zippable = {
		[binaryName]: await readBytes(binaryPath),
		LICENSE: await readBytes(join(metadata.workspace_root, 'LICENSE')),
		'README.md': await readBytes(join(metadata.workspace_root, 'README.md')),
	};

	const crates = collectRuntimeExternalCrates(metadata, rootPkg.id);
	for (const pkg of crates) {
		const licenseFiles = await findCrateLicenseFiles(pkg);
		if (licenseFiles.length === 0) {
			console.warn(`Warning: no license file found for ${pkg.name}@${pkg.version}, skipping`);
			continue;
		}
		for (const filePath of licenseFiles) {
			const zipEntryName = `LICENSES/${pkg.name}-${pkg.version}-${basename(filePath)}.txt`;
			entries[zipEntryName] = await readBytes(filePath);
		}
	}

	const encoder = new TextEncoder();
	for (const ext of EXTERNAL_LICENSES) {
		const res = await fetch(ext.rawUrl);
		if (!res.ok) {
			throw new Error(`Failed to fetch ${ext.rawUrl}: ${res.status} ${res.statusText}`);
		}
		const text = `Source: ${ext.source}\n\n${await res.text()}`;
		entries[`LICENSES/${ext.filename}`] = encoder.encode(text);
	}

	const zipped = zipSync(entries, { level: 9 });
	const outDir = join(metadata.workspace_root, DIST_DIR);
	await mkdir(outDir, { recursive: true });

	const outPath = join(outDir, `${packageName}-${rootPkg.version}.zip`);
	await Bun.write(outPath, zipped);

	console.log(`Created ${outPath}`);
	console.log('Signing...');
	await $`gpg --armor --detach-sign --output ${outPath}.asc ${outPath}`;
	console.log('Done');
}

await main();
