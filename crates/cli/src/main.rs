mod io_ops;
mod json_out;
mod map_version;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use cs2_demo_upgrade_core::convert::{self, Progress, UpgradeReport, Verify, port_14089, port_14130, port_14155};
use cs2_demo_upgrade_core::demo::{self, Demo, verify};
use io_ops::{
	BatchJob, OverwriteChoice, PartialFile, collect_batch_jobs, confirm_batch, confirm_single_overwrite,
	default_output_path, ensure_distinct_output, map_file, pause_if_standalone_console,
};
use json_out::Event;
use rayon::{ThreadPool, ThreadPoolBuilder};
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[cfg(windows)]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const BATCH_LIST_LIMIT: usize = 20;

const VERSION: &str = concat!(
	env!("CARGO_PKG_VERSION"),
	"\n\nCopyright (C) 2026 ChetdeJong\n",
	"License GPLv3+: GNU GPL version 3 or later <https://gnu.org/licenses/gpl.html>\n",
	"This is free software: you are free to change and redistribute it.\n",
	"There is NO WARRANTY, to the extent permitted by law."
);

#[derive(Parser)]
#[command(
	name = "VersionUpgrade",
	version = VERSION,
	about = "Upgrade and trim CS2 demos",
	args_conflicts_with_subcommands = true
)]
struct Cli {
	/// Request a compatible Workshop map in converted playback copies (requires Steam access).
	#[arg(long, conflicts_with = "out")]
	map_compat: bool,
	#[command(subcommand)]
	command: Option<Command>,

	/// Demo file(s) or folder(s) containing demos
	#[arg(value_name = "DEMO_OR_DIR")]
	inputs: Vec<PathBuf>,

	/// Output file (for a single demo) or output folder (for batch input)
	#[arg(short = 'o', long = "output", value_name = "OUT")]
	output: Option<PathBuf>,

	/// Include subfolders when an input is a folder
	#[arg(short = 'r', long)]
	recursive: bool,

	/// Overwrite existing output files and skip confirmation prompts
	#[arg(long)]
	force: bool,

	/// Check output during and after conversion (slower)
	#[arg(long)]
	verify: bool,

	/// Playback protocol for legacy demos. Already-AG2 demos keep their protocol in 14201 mode.
	#[arg(long, value_enum, default_value = "14201")]
	target: Target,

	/// Worker threads to use (default: auto, up to 16 for 14201 or 10 for 14155)
	#[arg(short = 'j', long, value_name = "N")]
	threads: Option<std::num::NonZeroUsize>,

	#[arg(short = 'v', long)]
	verbose: bool,

	/// Emit newline-delimited JSON (NDJSON) events to stdout
	#[arg(long)]
	json: bool,

	#[command(flatten)]
	receipt: ReceiptOptions,
}

#[derive(Args)]
struct ReceiptOptions {
	/// Write DemoWriter-compatible candidate.dem and upgrade-receipt.json to a directory
	#[arg(long, conflicts_with_all = ["output", "force", "recursive", "verify", "json"])]
	out: Option<PathBuf>,

	/// Parallel batch workers for --out (0 = auto)
	#[arg(long, requires = "out", conflicts_with = "threads", default_value_t = 0)]
	workers: usize,
	/// Skip batch items with an existing verified receipt
	#[arg(long, requires = "out")]
	skip_existing: bool,
	/// Keep verification receipts without writing candidate.dem
	#[arg(long, requires = "out")]
	audit_only: bool,
	/// Omit SHA-256 file hashes from receipts
	#[arg(long, requires = "out")]
	no_hash: bool,
	/// Timing mode label for receipts
	#[arg(long, requires = "out", default_value = "idle-only")]
	timing_mode: String,
	/// Override the embedded AG2 and asset profiles
	#[arg(long)]
	profiles_dir: Option<PathBuf>,
	/// Override the embedded target reference demo
	#[arg(long)]
	target_reference: Option<PathBuf>,
	/// CS2 game root for external fallback assets
	#[arg(long)]
	game_dir: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Target {
	#[value(name = "14201")]
	Current,
	#[value(name = "14155")]
	Ag2,
}

#[derive(Clone, Copy)]
struct ConvertOptions<'ctx> {
	map_compat: bool,
	target: Target,
	verify: Verify,
	threads: usize,
	current_pool: Option<&'ctx ThreadPool>,
	in_current_pool: bool,
	current_ctx: Option<&'ctx demo_writer::upgrader::UpgraderContext>,
}

impl ConvertOptions<'_> {
	fn from_cli(cli: &Cli) -> Self {
		let cap = match cli.target {
			Target::Current => 16,
			Target::Ag2 => 10,
		};
		let threads = cli.threads.map_or_else(
			|| {
				std::thread::available_parallelism()
					.map_or(1, std::num::NonZeroUsize::get)
					.min(cap)
			},
			std::num::NonZeroUsize::get,
		);
		Self {
			map_compat: cli.map_compat,
			target: cli.target,
			verify: if cli.verify { Verify::On } else { Verify::Off },
			threads,
			current_pool: None,
			in_current_pool: false,
			current_ctx: None,
		}
	}

	fn with_threads(self, threads: usize) -> Self {
		Self { threads, ..self }
	}
}

fn validate_current_overrides(cli: &Cli) -> Result<()> {
	let has_current_overrides = cli.receipt.profiles_dir.is_some()
		|| cli.receipt.target_reference.is_some()
		|| cli.receipt.game_dir.is_some();
	if matches!(cli.target, Target::Ag2) && has_current_overrides {
		bail!("--profiles-dir, --target-reference, and --game-dir only apply to --target 14201");
	}
	Ok(())
}

fn load_current_context(receipt: &ReceiptOptions) -> Result<demo_writer::upgrader::UpgraderContext> {
	use demo_writer::upgrader::UpgraderContext;

	if receipt.target_reference.is_none() && receipt.profiles_dir.is_none() && receipt.game_dir.is_none() {
		UpgraderContext::load_embedded()
	} else {
		UpgraderContext::load_with_overrides(
			receipt.target_reference.as_deref(),
			receipt.profiles_dir.as_deref(),
			receipt.game_dir.as_deref(),
		)
	}
	.map_err(|err| anyhow::anyhow!("load 14201 upgrade assets: {err:#}"))
}

fn batch_worker_count(target: Target, threads: usize, jobs_len: usize) -> usize {
	if jobs_len <= 1 || threads <= 1 {
		return 1;
	}
	match target {
		Target::Current => threads.min(jobs_len).min(4),
		// Allocate >= 5 threads per 14155 pipeline so worker pools stay populated without thrashing.
		Target::Ag2 => (threads / 5).clamp(1, jobs_len.min(4)),
	}
}

#[derive(Subcommand)]
enum Command {
	/// Recover inspect animations from retained inputs in a previous 14201 conversion
	RepairInspects {
		demo: PathBuf,
		#[arg(short, long)]
		output: PathBuf,
	},
	/// Resolve historical map selection, optionally creating a separate playback copy
	MapVersion(map_version::Args),
	/// Structurally check an existing demo without converting it
	Verify {
		#[arg(value_name = "DEMO")]
		demo: PathBuf,
		/// Additionally roundtrip-check up to N packets with DemoWriter
		#[arg(long)]
		roundtrip_limit: Option<usize>,
		/// Accept a source map header only for a verified compatibility mapping
		#[arg(long, conflicts_with = "roundtrip_limit")]
		map_compat: bool,
		/// Use the installed Workshop compatibility table for this check
		#[arg(long, requires = "map_compat")]
		game_dir: Option<PathBuf>,
	},
	/// Trim a round, round range, or tick window, optionally upgrading it to 14201
	Trim(demo_writer::TrimArgs),
}

fn run_verify(path: &Path, map_compat: bool, game_dir: Option<&Path>) -> Result<()> {
	let map = map_file(path)?;
	let demo = Demo::parse(&map).with_context(|| format!("parse {}", path.display()))?;
	let report = if map_compat {
		let (patch, protocol) = map_version::playback_pair(path, game_dir)?;
		verify::run_for_map_copy(&demo, patch, protocol)
	} else {
		verify::run(&demo)
	};
	println!(
		"frames {}, packets {}, net messages {}",
		report.frames, report.packets, report.messages
	);
	let fmt_opt = |v: Option<i32>| v.map_or_else(|| "none".to_string(), demo::format_patch);
	println!(
		"protocol: header {}, ServerInfo {}",
		fmt_opt(report.header_protocol),
		fmt_opt(report.server_info_protocol)
	);
	for warning in &report.warnings {
		println!("warning: {warning}");
	}
	for error in &report.errors {
		println!("error: {error}");
	}
	if !report.ok() {
		bail!("{} verification error(s)", report.errors.len());
	}
	println!("OK");
	Ok(())
}

fn format_14089_stats(report: &port_14089::Report) -> String {
	format!(
		"port14089: frames {}, entities removed {}, fields copied {}, requantised {}, dropped {}, models remapped {}",
		report.frames,
		report.entities_removed,
		report.fields_copied,
		report.fields_requantised,
		report.fields_dropped,
		report.models_remapped,
	)
}

fn format_14130_stats(report: &port_14130::Report) -> String {
	format!(
		"port14130: frames {}, models replaced {}, models injected {}",
		report.frames, report.models_replaced, report.models_injected
	)
}

fn format_14155_stats(report: &port_14155::Report) -> String {
	format!(
		"port14155: frames {}, entities removed {}, fields copied {}, requantised {}, dropped {}, resources remapped {}, recipes {}, particles {}, mag drops {}, flinches {}",
		report.frames,
		report.entities_removed,
		report.fields_copied,
		report.fields_requantised,
		report.fields_dropped,
		report.resources_remapped,
		report.recipes_emitted,
		report.particles_emitted,
		report.mag_drops_emitted,
		report.flinches_triggered,
	)
}

fn collect_verbose_lines(report: &UpgradeReport) -> Vec<String> {
	let mut lines = Vec::new();
	if let Some(r) = &report.port_14089 {
		lines.push(format_14089_stats(r));
	}
	if let Some(r) = &report.port_14130 {
		lines.push(format_14130_stats(r));
	}
	lines.push(format_14155_stats(&report.port_14155));
	lines
}

fn collect_warnings(report: &UpgradeReport) -> Vec<String> {
	let mut warnings = Vec::new();
	if let Some(r) = &report.port_14089
		&& r.unknown_pawn_models > 0
	{
		warnings.push(format!("{} pawn entries had unknown models", r.unknown_pawn_models));
	}
	if report.port_14155.unknown_pawn_models > 0 {
		warnings.push(format!(
			"{} pawn entries had unknown models",
			report.port_14155.unknown_pawn_models
		));
	}
	if report.port_14155.hit_bones_unmapped > 0 {
		warnings.push(format!(
			"{} hit-bone writes were outside the 14155 bone map",
			report.port_14155.hit_bones_unmapped
		));
	}
	warnings
}

struct ConvertedDemo {
	bytes_in: u64,
	bytes_out: u64,
	patch_from: i32,
	patch_to: i32,
	legacy_report: Option<UpgradeReport>,
	current_stages: Option<demo_writer::upgrader::StageTimings>,
	warnings: Vec<String>,
	convert_elapsed: Duration,
	verify_elapsed: Option<Duration>,
	total_elapsed: Duration,
}

fn convert_demo(
	input_path: &Path,
	out_path: &Path,
	options: ConvertOptions<'_>,
	on_progress: &mut (dyn FnMut(Progress) + Send),
) -> Result<ConvertedDemo> {
	if matches!(options.target, Target::Current) {
		return convert_current(input_path, out_path, options, on_progress);
	}
	let map = map_file(input_path)?;
	let demo = Demo::parse(&map).with_context(|| format!("parse {}", input_path.display()))?;

	if let Some(server) = map_version::server(&demo)? {
		anyhow::ensure!(server as i32 == demo::patch_version(&demo)?, "header and server protocol differ. Use the original input instead of a map playback copy");
	}
	let total_start = Instant::now();
	let (partial, file) = PartialFile::create(out_path)?;
	let writer = BufWriter::with_capacity(256 * 1024, file);

	let (mut writer, report) = convert::upgrade(&demo, writer, options.verify, options.threads, on_progress)?;
	writer.flush().context("flush converted demo")?;
	drop(writer);
	let convert_elapsed = total_start.elapsed();

	let verify_elapsed = if options.verify == Verify::On {
		let verify_start = Instant::now();
		// Drop the mapping before committing so Windows does not reject renaming `.partial`.
		{
			let written_map = map_file(partial.path())?;
			let written_demo =
				Demo::parse(&written_map).with_context(|| format!("parse {}", partial.path().display()))?;
			convert::check_output(&demo, &written_demo)?;
			let verify_report = verify::run(&written_demo);
			if !verify_report.ok() {
				bail!(
					"output failed structural verification: {}",
					verify_report.errors.join("; ")
				);
			}
		}
		Some(verify_start.elapsed())
	} else {
		None
	};

	let mut warnings = collect_warnings(&report);
	if options.map_compat && report.patch_from != report.patch_to as i32 {
		warnings.extend(map_version::apply(input_path, partial.path())?);
	}
	partial.commit()?;
	let total_elapsed = total_start.elapsed();

	Ok(ConvertedDemo {
		bytes_in: map.len() as u64,
		bytes_out: report.bytes_out,
		patch_from: report.patch_from,
		patch_to: report.patch_to as i32,
		warnings,
		legacy_report: Some(report),
		current_stages: None,
		convert_elapsed,
		verify_elapsed,
		total_elapsed,
	})
}

fn format_current_timings(stages: &demo_writer::upgrader::StageTimings) -> String {
	format!(
		"14201: base {:.2}s, weapon {:.2}s ({}), assets {:.2}s, body {:.2}s, gate {:.2}s ({}), bodygroups {:.2}s, verify {:.2}s",
		stages.base_sec,
		stages.weapon_timing_sec,
		stages.weapon_timing_mode,
		stages.assets_sec,
		stages.body_and_aim_sec,
		stages.render_gate_sec,
		stages.render_gate_mode,
		stages.weapon_bodygroups_sec,
		stages.verify_sec,
	)
}

fn convert_current(
	input_path: &Path,
	out_path: &Path,
	options: ConvertOptions<'_>,
	on_progress: &mut (dyn FnMut(Progress) + Send),
) -> Result<ConvertedDemo> {
	use demo_writer::upgrader::{
		AG2_PROTOCOL_CUTOFF, TARGET_PROTOCOL, UpgraderContext, upgrade_demo_to_path_with_progress,
	};

	let total_start = Instant::now();
	let bytes_in = std::fs::metadata(input_path)
		.with_context(|| format!("stat {}", input_path.display()))?
		.len();
	let owned_ctx;
	let ctx = match options.current_ctx {
		Some(ctx) => ctx,
		None => {
			owned_ctx = UpgraderContext::load_embedded()
				.map_err(|err| anyhow::anyhow!("load 14201 upgrade assets: {err:#}"))?;
			&owned_ctx
		}
	};
	let staged = if options.verify == Verify::On || options.map_compat {
		let parent = match out_path.parent() {
			Some(p) if !p.as_os_str().is_empty() => p,
			_ => Path::new("."),
		};
		std::fs::create_dir_all(parent).with_context(|| format!("create directory {}", parent.display()))?;
		// Release the staging handle so `upgrade_demo_to_path_with_progress` can persist onto `temp_path`.
		Some(
			tempfile::Builder::new()
				.suffix(".partial")
				.tempfile_in(parent)
				.with_context(|| format!("create temporary output in {}", parent.display()))?
				.into_temp_path(),
		)
	} else {
		None
	};
	let stage_target = staged.as_deref().unwrap_or(out_path);
	let progress_cb = Mutex::new(on_progress);
	let convert = || {
		upgrade_demo_to_path_with_progress(input_path, stage_target, ctx, false, false, |p| {
			if let Ok(mut cb) = progress_cb.lock() {
				cb(Progress {
					stage: p.stage,
					done: p.step,
					total: p.total_steps,
				});
			}
		})
	};
	let meta = if options.in_current_pool {
		convert()
	} else if let Some(pool) = options.current_pool {
		pool.install(convert)
	} else {
		ThreadPoolBuilder::new()
			.num_threads(options.threads)
			.build()?
			.install(convert)
	}
	.map_err(|error| {
		// Inspect the signon only on failure, keeping the normal 14201 path single pass.
		if map_version::is_playback_copy(input_path) {
			error.context("map playback copy already converted. Use the original recording for conversion")
		} else if error.to_string().contains("targets a create/delete entry") {
			error.context("cannot safely rewrite this entity lifetime. Try --target 14155 on the original input")
		} else {
			error
		}
	})?;
	let convert_elapsed = total_start.elapsed();
	let mut warnings = Vec::new();
	let verify_elapsed = if let Some(temp_path) = staged {
		let verify_start = Instant::now();
		// Drop the mapping before persisting so Windows does not reject renaming the temp file.
		{
			let written_map = map_file(&temp_path)?;
			let written_demo =
				Demo::parse(&written_map).with_context(|| format!("parse {}", temp_path.display()))?;
			let report = verify::run(&written_demo);
			if !report.ok() {
				bail!("output failed structural verification: {}", report.errors.join("; "));
			}
		}
		let elapsed = verify_start.elapsed();
		if options.map_compat && meta.source_protocol < AG2_PROTOCOL_CUTOFF {
			warnings.extend(map_version::apply(input_path, &temp_path)?);
		}
		temp_path
			.persist(out_path)
			.map_err(|err| err.error)
			.with_context(|| format!("write converted demo to {}", out_path.display()))?;
		Some(elapsed)
	} else {
		None
	};
	let patch_to = if meta.source_protocol >= AG2_PROTOCOL_CUTOFF {
		meta.source_protocol
	} else {
		TARGET_PROTOCOL
	};
	if let Some(stages) = &meta.stages
		&& let Some(err) = &stages.render_gate_error
	{
		warnings.push(format!("render gate fallback ({}): {err}", stages.render_gate_mode));
	}
	Ok(ConvertedDemo {
		bytes_in,
		bytes_out: meta.output_bytes_len,
		patch_from: meta.source_protocol as i32,
		patch_to: patch_to as i32,
		legacy_report: None,
		current_stages: meta.stages,
		warnings,
		convert_elapsed,
		verify_elapsed,
		total_elapsed: total_start.elapsed(),
	})
}

fn convert_one_text(
	input_path: &Path,
	out_path: &Path,
	options: ConvertOptions<'_>,
	verbose: bool,
	show_progress: bool,
) -> Result<String> {
	use std::fmt::Write as _;

	let unit = match options.target {
		Target::Current => "steps",
		Target::Ag2 => "frames",
	};
	let mut progress_open = false;
	let mut on_progress = |p: Progress| {
		if !show_progress {
			return;
		}
		eprint!("\r{}: {}/{} {unit}", p.stage, p.done, p.total);
		if p.done == p.total {
			eprintln!();
			progress_open = false;
		} else {
			progress_open = true;
		}
	};

	let result = convert_demo(input_path, out_path, options, &mut on_progress);
	if progress_open {
		eprintln!();
	}
	let converted = result?;

	let mut out = String::new();
	let _ = writeln!(out, "Converted: {}", out_path.display());
	let _ = writeln!(
		out,
		"Patch {} -> {}; Size {:.2} -> {:.2} MiB",
		demo::format_patch(converted.patch_from),
		demo::format_patch(converted.patch_to),
		converted.bytes_in as f64 / (1024.0 * 1024.0),
		converted.bytes_out as f64 / (1024.0 * 1024.0)
	);
	let _ = writeln!(out, "Time total: {:.2}s", converted.total_elapsed.as_secs_f64());

	if verbose {
		if let Some(report) = &converted.legacy_report {
			for line in collect_verbose_lines(report) {
				let _ = writeln!(out, "{line}");
			}
		}
		if let Some(stages) = &converted.current_stages {
			let _ = writeln!(out, "{}", format_current_timings(stages));
		}
		match converted.verify_elapsed {
			Some(elapsed) => {
				let _ = writeln!(
					out,
					"timing: convert {:.2}s, verify {:.2}s",
					converted.convert_elapsed.as_secs_f64(),
					elapsed.as_secs_f64()
				);
			}
			None => {
				let _ = writeln!(out, "timing: convert {:.2}s", converted.convert_elapsed.as_secs_f64());
			}
		}
	}
	#[cfg(feature = "bench-timings")]
	if let Some(report) = &converted.legacy_report {
		format_bench_timings(&mut out, &report.timings, converted.verify_elapsed);
	}
	for warning in converted.warnings {
		let _ = writeln!(out, "warning: {warning}");
	}
	Ok(out)
}

fn convert_one_json(input_path: &Path, out_path: &Path, options: ConvertOptions<'_>) -> Result<(), ()> {
	let input_str = input_path.to_string_lossy();
	let output_str = out_path.to_string_lossy();
	json_out::emit(&Event::Start {
		input: &input_str,
		output: &output_str,
	});

	let mut on_progress = |p: Progress| {
		json_out::emit(&Event::Progress {
			input: &input_str,
			stage: p.stage,
			done: p.done,
			total: p.total,
		});
	};

	match convert_demo(input_path, out_path, options, &mut on_progress) {
		Ok(converted) => {
			json_out::emit(&Event::Done {
				input: &input_str,
				output: &output_str,
				patch_from: demo::format_patch(converted.patch_from),
				patch_to: demo::format_patch(converted.patch_to),
				bytes_in: converted.bytes_in,
				bytes_out: converted.bytes_out,
				elapsed_ms: converted.total_elapsed.as_millis() as u64,
				warnings: converted.warnings,
			});
			Ok(())
		}
		Err(err) => {
			json_out::emit(&Event::Error {
				input: Some(&input_str),
				message: format!("{err:#}"),
			});
			Err(())
		}
	}
}

#[cfg(feature = "bench-timings")]
fn format_bench_timings(
	out: &mut String,
	timings: &convert::BenchTimings,
	verify_elapsed: Option<std::time::Duration>,
) {
	use std::fmt::Write as _;

	let ms = |ns: u64| ns as f64 / 1_000_000.0;
	let tot = timings.totals();
	let _ = writeln!(out, "bench-timings (ms):");
	let _ = writeln!(
		out,
		"  setup  : {:7.1}ms | compress {:6.1}ms | write {:6.1}ms | upgrade_total {:7.1}ms{}",
		ms(timings.setup_ns),
		ms(timings.compress_ns),
		ms(timings.disk_write_ns),
		ms(timings.total_ns),
		verify_elapsed.map_or_else(String::new, |d| format!(" | verify {:6.1}ms", d.as_secs_f64() * 1000.0)),
	);
	let mut push_stage = |name: &str, s: &convert::StageTimings| {
		if s.total_ns == 0 {
			return;
		}
		let _ = writeln!(
			out,
			"  {name:7}: total {:7.1}ms | decomp {:6.1} | split {:6.1} | edec {:6.1} | map {:6.1} | ag2 {:6.1} | rec {:6.1} | eenc {:6.1} | join {:6.1}",
			ms(s.total_ns),
			ms(s.decompress_ns),
			ms(s.packet_split_ns),
			ms(s.entity_decode_ns),
			ms(s.schema_map_ns),
			ms(s.ag2_eval_ns),
			ms(s.recipe_encode_ns),
			ms(s.entity_encode_ns),
			ms(s.packet_join_ns),
		);
	};
	push_stage("14089", &timings.stage_14089);
	push_stage("14130", &timings.stage_14130);
	push_stage("14155", &timings.stage_14155);
	push_stage("sum", &tot);
}

fn run_single(input_path: &Path, cli: &Cli) -> Result<ExitCode> {
	if cli.recursive {
		bail!("--recursive (-r) only applies when input is a folder");
	}
	let out_path = cli.output.clone().unwrap_or_else(|| default_output_path(input_path));
	if out_path.is_dir() {
		bail!("output path is a directory: {}", out_path.display());
	}
	ensure_distinct_output(input_path, &out_path)?;
	if !confirm_single_overwrite(&out_path, cli.force, cli.json)? {
		println!("Aborted.");
		return Ok(ExitCode::SUCCESS);
	}

	let current_ctx = matches!(cli.target, Target::Current)
		.then(|| load_current_context(&cli.receipt))
		.transpose()?;
	let options = ConvertOptions {
		current_ctx: current_ctx.as_ref(),
		..ConvertOptions::from_cli(cli)
	};
	if cli.json {
		return Ok(match convert_one_json(input_path, &out_path, options) {
			Ok(()) => ExitCode::SUCCESS,
			Err(()) => ExitCode::FAILURE,
		});
	}
	println!("{}", input_path.display());
	let summary = convert_one_text(input_path, &out_path, options, cli.verbose, true)?;
	print!("{summary}");
	Ok(ExitCode::SUCCESS)
}

fn print_batch_found(inputs: &[PathBuf], jobs: &[BatchJob], recursive: bool) {
	let total_found = jobs.len();
	let single_dir = (inputs.len() == 1 && inputs[0].is_dir()).then_some(inputs[0].as_path());
	if let Some(dir) = single_dir {
		println!(
			"Found {total_found} demo(s) in {}{}",
			dir.display(),
			if recursive { " (recursive)" } else { "" }
		);
	} else {
		println!("Found {total_found} demo(s)");
	}
	if total_found <= BATCH_LIST_LIMIT {
		for job in jobs {
			let shown = single_dir
				.and_then(|dir| job.input.strip_prefix(dir).ok())
				.unwrap_or(&job.input);
			println!("  {}", shown.display());
		}
	}
}

fn run_batch_workers(batch_workers: usize, current_pool: Option<&ThreadPool>, worker_loop: &(dyn Fn() + Send + Sync)) {
	if let Some(pool) = current_pool {
		use rayon::prelude::*;

		pool.install(|| (0..batch_workers).into_par_iter().for_each(|_| worker_loop()));
	} else {
		std::thread::scope(|scope| {
			for _ in 0..batch_workers {
				scope.spawn(worker_loop);
			}
		});
	}
}

fn run_batch_json(jobs: &[BatchJob], options: ConvertOptions<'_>, batch_workers: usize) -> ExitCode {
	if batch_workers == 1 {
		let mut failed = false;
		for job in jobs {
			if convert_one_json(&job.input, &job.output, options).is_err() {
				failed = true;
			}
		}
		return if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS };
	}

	use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

	let current_pool = options.current_pool;
	let options = ConvertOptions {
		current_pool: None,
		in_current_pool: current_pool.is_some(),
		..options.with_threads((options.threads / batch_workers).max(1))
	};
	let next_idx = AtomicUsize::new(0);
	let failed = AtomicBool::new(false);

	run_batch_workers(batch_workers, current_pool, &|| {
		loop {
			let idx = next_idx.fetch_add(1, Ordering::Relaxed);
			let Some(job) = jobs.get(idx) else {
				break;
			};
			if convert_one_json(&job.input, &job.output, options).is_err() {
				failed.store(true, Ordering::Relaxed);
			}
		}
	});

	if failed.load(Ordering::Relaxed) {
		ExitCode::FAILURE
	} else {
		ExitCode::SUCCESS
	}
}

fn run_batch_text(
	jobs: &[BatchJob],
	options: ConvertOptions<'_>,
	batch_workers: usize,
	verbose: bool,
) -> (usize, usize) {
	let to_run = jobs.len();
	println!("Converting {to_run} demo(s)...");
	let _ = std::io::stdout().flush();

	if batch_workers == 1 {
		let mut succeeded = 0usize;
		let mut failed = 0usize;
		for (i, job) in jobs.iter().enumerate() {
			println!("[{}/{}] {}", i + 1, to_run, job.input.display());
			match convert_one_text(&job.input, &job.output, options, verbose, true) {
				Ok(summary) => {
					print!("{summary}");
					succeeded += 1;
				}
				Err(err) => {
					eprintln!("error: {}: {err:#}", job.input.display());
					failed += 1;
				}
			}
		}
		return (succeeded, failed);
	}

	use std::sync::atomic::{AtomicUsize, Ordering};

	let current_pool = options.current_pool;
	let options = ConvertOptions {
		current_pool: None,
		in_current_pool: current_pool.is_some(),
		..options.with_threads((options.threads / batch_workers).max(1))
	};
	let next_idx = AtomicUsize::new(0);
	let done_count = AtomicUsize::new(0);
	let out_lock = Mutex::new(());
	let ok_count = AtomicUsize::new(0);
	let err_count = AtomicUsize::new(0);

	run_batch_workers(batch_workers, current_pool, &|| {
		loop {
			let idx = next_idx.fetch_add(1, Ordering::Relaxed);
			let Some(job) = jobs.get(idx) else {
				break;
			};
			let res = convert_one_text(&job.input, &job.output, options, verbose, false);
			let finished = done_count.fetch_add(1, Ordering::Relaxed) + 1;
			let _guard = out_lock.lock().unwrap();
			match res {
				Ok(summary) => {
					ok_count.fetch_add(1, Ordering::Relaxed);
					println!("[{finished}/{to_run}] {}", job.input.display());
					print!("{summary}");
				}
				Err(err) => {
					err_count.fetch_add(1, Ordering::Relaxed);
					eprintln!("[{finished}/{to_run}] error: {}: {err:#}", job.input.display());
				}
			}
		}
	});

	(ok_count.load(Ordering::Relaxed), err_count.load(Ordering::Relaxed))
}

fn run_batch(inputs: &[PathBuf], cli: &Cli) -> Result<ExitCode> {
	let has_dir = inputs.iter().any(|p| p.is_dir());
	if cli.recursive && !has_dir {
		bail!("--recursive (-r) only applies when an input is a folder");
	}
	let mut jobs = collect_batch_jobs(inputs, cli.output.as_deref(), cli.recursive)?;
	if jobs.is_empty() {
		if !cli.json {
			if inputs.len() == 1 {
				println!("No demos found in {}", inputs[0].display());
			} else {
				println!("No demos found.");
			}
		}
		return Ok(ExitCode::SUCCESS);
	}

	let existing_count = jobs.iter().filter(|j| j.output.exists()).count();
	if !cli.json {
		print_batch_found(inputs, &jobs, cli.recursive);
	}

	let mut skipped = 0usize;
	match confirm_batch(jobs.len(), existing_count, cli.force, cli.json)? {
		OverwriteChoice::OverwriteAll => {}
		OverwriteChoice::SkipExisting => {
			jobs.retain(|j| {
				if j.output.exists() {
					skipped += 1;
					false
				} else {
					true
				}
			});
			if jobs.is_empty() {
				println!("All {skipped} output file(s) already exist; nothing to convert.");
				return Ok(ExitCode::SUCCESS);
			}
		}
		OverwriteChoice::Abort => {
			println!("Aborted.");
			return Ok(ExitCode::SUCCESS);
		}
	}

	let options = ConvertOptions::from_cli(cli);
	let batch_workers = batch_worker_count(options.target, options.threads, jobs.len());
	if batch_workers > 1 {
		// Starting large demos first reduces the long tail of a mixed batch.
		jobs.sort_by_cached_key(|job| std::cmp::Reverse(std::fs::metadata(&job.input).map_or(0, |m| m.len())));
	}
	let current_ctx = matches!(options.target, Target::Current)
		.then(|| load_current_context(&cli.receipt))
		.transpose()?;
	let current_pool = (matches!(options.target, Target::Current) && batch_workers > 1)
		.then(|| ThreadPoolBuilder::new().num_threads(options.threads).build())
		.transpose()?;
	let options = ConvertOptions {
		current_pool: current_pool.as_ref(),
		current_ctx: current_ctx.as_ref(),
		..options
	};

	if cli.json {
		return Ok(run_batch_json(&jobs, options, batch_workers));
	}

	let batch_start = Instant::now();
	let (succeeded, failed) = run_batch_text(&jobs, options, batch_workers, cli.verbose);
	println!(
		"Batch done in {:.2}s: {succeeded} converted, {skipped} skipped, {failed} failed",
		batch_start.elapsed().as_secs_f64()
	);
	if failed > 0 {
		bail!("{failed} of {} demo(s) failed", jobs.len());
	}
	Ok(ExitCode::SUCCESS)
}

fn run_receipts(cli: &Cli, out: &Path) -> Result<()> {
	use demo_writer::upgrader::{UpgradeConfig, resolve_worker_count, upgrade_batch, upgrade_single};

	let [input] = cli.inputs.as_slice() else {
		bail!("--out requires one demo file or one directory");
	};
	if matches!(cli.target, Target::Ag2) {
		bail!("use -o or --output with --target 14155");
	}
	let target = &cli.receipt;
	let ctx = std::sync::Arc::new(load_current_context(target)?);
	let config = UpgradeConfig {
		audit_only: target.audit_only,
		skip_hash: target.no_hash,
		timing_mode: target.timing_mode.clone(),
	};
	let workers = cli
		.threads
		.map_or_else(|| resolve_worker_count(target.workers), std::num::NonZeroUsize::get);
	if input.is_dir() {
		let summary = upgrade_batch(
			input,
			out,
			&ctx,
			&config,
			workers,
			target.skip_existing,
		)?;
		println!(
			"batch complete: {}/{} passed in {:.2}s -> {}",
			summary.passed,
			summary.total,
			summary.wall_sec,
			out.join("batch-summary.json").display()
		);
	} else {
		if !config.audit_only {
			ensure_distinct_output(input, &out.join("candidate.dem"))?;
		}
		let report = if cli.threads.is_some() {
			ThreadPoolBuilder::new()
				.num_threads(workers)
				.build()?
				.install(|| upgrade_single(input, out, &ctx, &config))
		} else {
			upgrade_single(input, out, &ctx, &config)
		};
		println!(
			"{} -> {} ({:.2}s)",
			input.display(),
			report.status,
			report.elapsed_total_sec
		);
		if cli.verbose
			&& let Some(stages) = &report.stages
		{
			println!("{}", format_current_timings(stages));
		}
		if report.status != "OFFLINE_VERIFIED_V1" {
			bail!("{}", report.error.unwrap_or_else(|| "upgrade failed".to_owned()));
		}
	}
	Ok(())
}

fn run(cli: Cli) -> Result<ExitCode> {
	if let Some(command) = cli.command {
		match command {
			Command::RepairInspects { demo, output } => {
				ensure_distinct_output(&demo, &output)?;
				anyhow::ensure!(!output.exists(), "output already exists");
				let data = map_file(&demo)?;
				let (repaired, count) = demo_writer::upgrader::repair::repair_inspects(&data)?;
				let parent = output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
				std::fs::create_dir_all(parent)?;
				let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
				tmp.write_all(&repaired)?;
				tmp.persist_noclobber(&output)?;
				println!("Restored {count} inspection starts in {}", output.display());
			}
			Command::MapVersion(args) => map_version::run(&args)?,
			Command::Verify { demo, roundtrip_limit, map_compat, game_dir } => {
				if let Some(limit) = roundtrip_limit {
					demo_writer::verify_demo_file(&demo, limit)?;
				}
				run_verify(&demo, map_compat, game_dir.as_deref())?;
			}
			Command::Trim(args) => demo_writer::run_trim(&args)?,
		}
		return Ok(ExitCode::SUCCESS);
	}

	if cli.inputs.is_empty() {
		bail!("no demo or folder specified; pass <DEMO_OR_DIR>..., `verify <DEMO>`, or `trim --help`");
	}
	validate_current_overrides(&cli)?;
	for path in &cli.inputs {
		if !path.exists() {
			bail!("input path does not exist: {}", path.display());
		}
	}

	if let Some(out) = &cli.receipt.out {
		run_receipts(&cli, out)?;
		return Ok(ExitCode::SUCCESS);
	}

	if cli.inputs.len() == 1 && !cli.inputs[0].is_dir() {
		run_single(&cli.inputs[0], &cli)
	} else {
		run_batch(&cli.inputs, &cli)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_both_output_conventions_and_trim() {
		let current = Cli::try_parse_from(["tool", "match.dem", "-o", "output.dem"]).unwrap();
		assert!(matches!(current.target, Target::Current));
		assert_eq!(current.output.as_deref(), Some(Path::new("output.dem")));
		let overridden = Cli::try_parse_from([
			"tool",
			"match.dem",
			"-o",
			"output.dem",
			"--profiles-dir",
			"profiles",
			"--target-reference",
			"ref.dem",
			"--game-dir",
			"csgo",
		])
		.unwrap();
		assert_eq!(overridden.receipt.profiles_dir.as_deref(), Some(Path::new("profiles")));
		assert_eq!(overridden.receipt.target_reference.as_deref(), Some(Path::new("ref.dem")));
		assert_eq!(overridden.receipt.game_dir.as_deref(), Some(Path::new("csgo")));
		assert!(validate_current_overrides(&overridden).is_ok());

		let legacy = Cli::try_parse_from(["tool", "match.dem", "--target", "14155", "--json"]).unwrap();
		assert!(matches!(legacy.target, Target::Ag2));
		assert!(legacy.json);
		assert!(validate_current_overrides(&legacy).is_ok());

		let invalid_legacy = Cli::try_parse_from([
			"tool",
			"match.dem",
			"--target",
			"14155",
			"--profiles-dir",
			"profiles",
		])
		.unwrap();
		assert!(validate_current_overrides(&invalid_legacy).is_err());

		let receipts = Cli::try_parse_from(["tool", "match.dem", "--out", "audit", "--no-hash"]).unwrap();
		assert_eq!(receipts.receipt.out.as_deref(), Some(Path::new("audit")));
		assert!(receipts.receipt.no_hash);
		let receipts_vj = Cli::try_parse_from(["tool", "match.dem", "--out", "audit", "-v", "-j", "4"]).unwrap();
		assert!(receipts_vj.verbose);
		assert_eq!(receipts_vj.threads.map(std::num::NonZeroUsize::get), Some(4));
		assert!(Cli::try_parse_from(["tool", "match.dem", "--out", "audit", "--workers", "2", "-j", "4"]).is_err());
		assert!(Cli::try_parse_from(["tool", "match.dem", "--no-hash"]).is_err());
		assert!(Cli::try_parse_from(["tool", "match.dem", "--workers", "2"]).is_err());
		assert!(Cli::try_parse_from(["tool", "match.dem", "-o", "output.dem", "--out", "audit"]).is_err());
		let trim = Cli::try_parse_from(["tool", "trim", "match.dem", "--round", "1", "--upgrade"]).unwrap();
		assert!(matches!(trim.command, Some(Command::Trim(_))));
	}

	#[test]
	fn batch_workers_and_timings_formatting() {
		assert_eq!(batch_worker_count(Target::Current, 16, 3), 3);
		assert_eq!(batch_worker_count(Target::Current, 16, 8), 4);
		assert_eq!(batch_worker_count(Target::Ag2, 10, 3), 2);
		assert_eq!(batch_worker_count(Target::Ag2, 16, 3), 3);
		assert_eq!(batch_worker_count(Target::Ag2, 4, 3), 1);
		assert_eq!(batch_worker_count(Target::Current, 16, 1), 1);

		let timings = demo_writer::upgrader::StageTimings {
			base_sec: 0.41,
			weapon_timing_sec: 0.12,
			weapon_timing_mode: "idle-only".into(),
			assets_sec: 0.08,
			body_and_aim_sec: 4.5,
			last_tick: None,
			checkpoint_ticks: Vec::new(),
			render_gate_sec: 0.03,
			render_gate_mode: "embedded".into(),
			render_gate_error: None,
			weapon_bodygroups_sec: 0.25,
			verify_sec: 0.30,
		};
		let formatted = format_current_timings(&timings);
		assert_eq!(
			formatted,
			"14201: base 0.41s, weapon 0.12s (idle-only), assets 0.08s, body 4.50s, gate 0.03s (embedded), bodygroups 0.25s, verify 0.30s"
		);
	}
}

fn main() -> ExitCode {
	let raw_json = std::env::args_os().any(|a| a == "--json");
	let cli = match Cli::try_parse() {
		Ok(cli) => cli,
		Err(err) => {
			let exit_code = err.exit_code();
			if exit_code != 0 && raw_json {
				json_out::emit(&Event::Error {
					input: None,
					message: err.render().to_string().trim().to_string(),
				});
			} else {
				let _ = err.print();
			}
			if !raw_json {
				pause_if_standalone_console();
			}
			return ExitCode::from(exit_code.clamp(0, 255) as u8);
		}
	};

	let json = cli.json;
	let code = match run(cli) {
		Ok(code) => code,
		Err(err) => {
			if json {
				json_out::emit(&Event::Error {
					input: None,
					message: format!("{err:#}"),
				});
			} else {
				eprintln!("Error: {err:?}");
			}
			ExitCode::FAILURE
		}
	};
	if !json {
		pause_if_standalone_console();
	}
	code
}
