mod io_ops;
mod json_out;
mod map_version;
mod readback;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use cs2_demo_upgrade_core::convert::{self, Progress, UpgradeReport, Verify, port_14089, port_14130, port_14155};
use cs2_demo_upgrade_core::demo::{self, Demo, verify};
use io_ops::{
	BatchJob, OverwriteChoice, PartialFile, collect_batch_jobs, confirm_batch, confirm_single_overwrite,
	default_output_path, ensure_distinct_output, map_file, pause_if_standalone_console,
};
use json_out::Event;
use rayon::ThreadPoolBuilder;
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

	/// Legacy conversion target. Protocols 14155 and newer pass through unchanged.
	#[arg(long, value_parser = ["14155"], default_value = "14155")]
	target: String,

	/// Worker threads to use (default: auto, up to 16)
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
}

#[derive(Clone, Copy)]
struct ConvertOptions {
	map_compat: bool,
	verify: Verify,
	threads: usize,
}

impl ConvertOptions {
	fn from_cli(cli: &Cli) -> Self {
		let cap = 16;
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
			verify: if cli.verify { Verify::On } else { Verify::Off },
			threads,
		}
	}

	fn with_threads(self, threads: usize) -> Self {
		Self { threads, ..self }
	}
}

// Short clips spend more time synchronizing the per-frame stages than they
// recover from parallel encoding. Give each active clip one worker instead.
// Keep the smaller file pool for long or mixed batches to bound peak memory.
fn batch_layout(threads: usize, jobs: usize, largest_bytes: u64) -> (usize, usize) {
	if jobs >= 8 && largest_bytes <= 16 * 1024 * 1024 {
		return (threads.min(jobs).min(16), 1);
	}
	let files = (threads / 4).clamp(1, jobs.clamp(1, 4));
	(files, (threads / files).max(1))
}

#[derive(Subcommand)]
enum Command {
	/// Binary pipe for sibling tools. No filesystem side effects or console prompts.
	#[command(hide = true)]
	ConvertStdio { threads: std::num::NonZeroUsize },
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
	/// Trim a round, round range, or tick window, optionally upgrading it to 14155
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
	report: Option<UpgradeReport>,
	warnings: Vec<String>,
	convert_elapsed: Duration,
	verify_elapsed: Option<Duration>,
	total_elapsed: Duration,
}

fn convert_demo(
	input_path: &Path,
	out_path: &Path,
	options: ConvertOptions,
	on_progress: &mut (dyn FnMut(Progress) + Send),
) -> Result<ConvertedDemo> {
	let map = map_file(input_path)?;
	let demo = Demo::parse(&map).with_context(|| format!("parse {}", input_path.display()))?;

	if let Some(server) = map_version::server(&demo)? {
		anyhow::ensure!(
			server as i32 == demo::patch_version(&demo)?,
			"header and server protocol differ. Use the original input instead of a map playback copy"
		);
	}
	let total_start = Instant::now();
	let patch = demo::patch_version(&demo)?;
	if patch >= convert::TARGET_PATCH as i32 {
		let verify_elapsed = if options.verify == Verify::On {
			let start = Instant::now();
			check_structure(&demo)?;
			Some(start.elapsed())
		} else {
			None
		};
		let start = Instant::now();
		let (partial, mut file) = PartialFile::create(out_path)?;
		file.write_all(&map)?;
		file.flush()?;
		drop(file);
		partial.commit()?;
		return Ok(ConvertedDemo {
			bytes_in: map.len() as u64,
			bytes_out: map.len() as u64,
			patch_from: patch,
			patch_to: patch,
			report: None,
			warnings: Vec::new(),
			convert_elapsed: start.elapsed(),
			verify_elapsed,
			total_elapsed: total_start.elapsed(),
		});
	}
	let (partial, file) = PartialFile::create(out_path)?;
	let parallel_check = options.verify == Verify::On && options.threads >= 6;
	let reader = parallel_check
		.then(|| std::fs::File::open(partial.path()))
		.transpose()?;
	let (report, checked_frames) = readback::run(file, reader, |out| {
		let writer = BufWriter::with_capacity(256 * 1024, out);
		let (mut writer, report) = convert::upgrade(
			&demo,
			writer,
			options.verify,
			options.threads - usize::from(parallel_check),
			on_progress,
		)?;
		writer.flush().context("flush converted demo")?;
		Ok(report)
	})?;
	let convert_elapsed = total_start.elapsed();

	let verify_elapsed = if options.verify == Verify::On {
		let verify_start = Instant::now();
		// Drop the mapping before committing so Windows does not reject renaming `.partial`.
		{
			let written_map = map_file(partial.path())?;
			let written_demo =
				Demo::parse(&written_map).with_context(|| format!("parse {}", partial.path().display()))?;
			if let Some(n) = checked_frames {
				anyhow::ensure!(n == written_demo.frames.len(), "incomplete output readback");
				port_14155::check_layout(&demo, &written_demo)?;
			} else {
				convert::check_output(&demo, &written_demo)?;
			}
			check_structure(&written_demo)?;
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
		report: Some(report),
		convert_elapsed,
		verify_elapsed,
		total_elapsed,
	})
}

fn check_structure(demo: &Demo<'_>) -> Result<()> {
	let report = verify::run(demo);
	anyhow::ensure!(
		report.ok(),
		"output failed structural verification: {}",
		report.errors.join("; ")
	);
	Ok(())
}

/// Shared conversion for the MIT trimmer, receipt writer, and sibling process.
fn convert_clip(input: &[u8], threads: usize) -> Result<Vec<u8>> {
	let demo = Demo::parse(input)?;
	let patch = demo::patch_version(&demo)?;
	if let Some(server) = map_version::server(&demo)? {
		anyhow::ensure!(server as i32 == patch, "map playback copies cannot be converted");
	}
	if patch >= convert::TARGET_PATCH as i32 {
		check_structure(&demo)?;
		return Ok(input.to_vec());
	}
	let writer = std::io::Cursor::new(Vec::with_capacity(input.len()));
	let (writer, _) = convert::upgrade(&demo, writer, Verify::On, threads, &mut |_| {})?;
	let bytes = writer.into_inner();
	let result = Demo::parse(&bytes)?;
	convert::check_output(&demo, &result)?;
	check_structure(&result)?;
	Ok(bytes)
}

fn convert_one_text(
	input_path: &Path,
	out_path: &Path,
	options: ConvertOptions,
	verbose: bool,
	show_progress: bool,
) -> Result<String> {
	use std::fmt::Write as _;

	let unit = "frames";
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
		if let Some(report) = &converted.report {
			for line in collect_verbose_lines(report) {
				let _ = writeln!(out, "{line}");
			}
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
	if let Some(report) = &converted.report {
		format_bench_timings(&mut out, &report.timings, converted.verify_elapsed);
	}
	for warning in converted.warnings {
		let _ = writeln!(out, "warning: {warning}");
	}
	Ok(out)
}

fn convert_one_json(input_path: &Path, out_path: &Path, options: ConvertOptions) -> Result<(), ()> {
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

	let options = ConvertOptions::from_cli(cli);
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

fn run_batch_workers(batch_workers: usize, worker_loop: &(dyn Fn() + Send + Sync)) {
	std::thread::scope(|scope| {
		for _ in 0..batch_workers {
			scope.spawn(worker_loop);
		}
	});
}

fn run_batch_json(jobs: &[BatchJob], options: ConvertOptions, batch_workers: usize) -> ExitCode {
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

	let next_idx = AtomicUsize::new(0);
	let failed = AtomicBool::new(false);

	run_batch_workers(batch_workers, &|| {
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

fn run_batch_text(jobs: &[BatchJob], options: ConvertOptions, batch_workers: usize, verbose: bool) -> (usize, usize) {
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

	let next_idx = AtomicUsize::new(0);
	let done_count = AtomicUsize::new(0);
	let out_lock = Mutex::new(());
	let ok_count = AtomicUsize::new(0);
	let err_count = AtomicUsize::new(0);

	run_batch_workers(batch_workers, &|| {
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
	// Start larger inputs first so the longest job does not delay the end of a batch.
	if options.threads > 1 {
		jobs.sort_by_cached_key(|job| std::cmp::Reverse(std::fs::metadata(&job.input).map_or(u64::MAX, |m| m.len())));
	}
	let largest = std::fs::metadata(&jobs[0].input).map_or(u64::MAX, |m| m.len());
	let (batch_workers, threads_per_job) = batch_layout(options.threads, jobs.len(), largest);
	let options = options.with_threads(threads_per_job);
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
	let target = &cli.receipt;
	let ctx = std::sync::Arc::new(demo_writer::upgrader::UpgraderContext::with_converter(
		convert_clip,
		ConvertOptions::from_cli(cli).threads,
	));
	let config = UpgradeConfig {
		audit_only: target.audit_only,
		skip_hash: target.no_hash,
		timing_mode: target.timing_mode.clone(),
	};
	let workers = cli
		.threads
		.map_or_else(|| resolve_worker_count(target.workers), std::num::NonZeroUsize::get);
	if input.is_dir() {
		let summary = upgrade_batch(input, out, &ctx, &config, workers, target.skip_existing)?;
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
				let parent = output
					.parent()
					.filter(|p| !p.as_os_str().is_empty())
					.unwrap_or(Path::new("."));
				std::fs::create_dir_all(parent)?;
				let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
				tmp.write_all(&repaired)?;
				tmp.persist_noclobber(&output)?;
				println!("Restored {count} inspection starts in {}", output.display());
			}
			Command::MapVersion(args) => map_version::run(&args)?,
			Command::Verify {
				demo,
				roundtrip_limit,
				map_compat,
				game_dir,
			} => {
				if let Some(limit) = roundtrip_limit {
					demo_writer::verify_demo_file(&demo, limit)?;
				}
				run_verify(&demo, map_compat, game_dir.as_deref())?;
			}
			Command::Trim(args) => demo_writer::run_trim_with_converter(&args, convert_clip)?,
			Command::ConvertStdio { threads } => {
				use std::io::Read;
				let mut input = Vec::new();
				std::io::stdin().lock().read_to_end(&mut input)?;
				let output = convert_clip(&input, threads.get())?;
				std::io::stdout().lock().write_all(&output)?;
			}
		}
		return Ok(ExitCode::SUCCESS);
	}

	if cli.inputs.is_empty() {
		bail!("no demo or folder specified; pass <DEMO_OR_DIR>..., `verify <DEMO>`, or `trim --help`");
	}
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
		assert_eq!(current.target, "14155");
		assert!(Cli::try_parse_from(["tool", "match.dem", "--target", "14201"]).is_err());
		assert!(Cli::try_parse_from(["tool", "match.dem", "--target", "14155"]).is_ok());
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
	fn batch_workers_are_bounded() {
		assert_eq!(batch_layout(16, 1, 2048), (1, 16));
		assert_eq!(batch_layout(16, 100, u64::MAX), (4, 4));
		assert_eq!(batch_layout(16, 24, 12 << 20), (16, 1));
		assert_eq!(batch_layout(32, 8, 16 << 20), (8, 1));
		assert_eq!(batch_layout(1, 100, 1024), (1, 1));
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
	let pipe = matches!(cli.command, Some(Command::ConvertStdio { .. }));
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
	if !json && !pipe {
		pause_if_standalone_console();
	}
	code
}
