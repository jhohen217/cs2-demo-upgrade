#[cfg(windows)]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod io_ops;
mod json_out;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use cs2_demo_upgrade_core::convert::{self, Progress, UpgradeReport, Verify, port_14089, port_14130, port_14155};
use cs2_demo_upgrade_core::demo::{self, Demo, verify};
use io_ops::{
	BatchJob, OverwriteChoice, PartialFile, collect_batch_jobs, confirm_batch, confirm_single_overwrite,
	default_output_path, ensure_distinct_output, map_file, pause_if_standalone_console,
};
use json_out::Event;
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

const BATCH_LIST_LIMIT: usize = 20;

const VERSION: &str = concat!(
	env!("CARGO_PKG_VERSION"),
	"\n\nCopyright (C) 2026 ChetdeJong\n",
	"License GPLv3+: GNU GPL version 3 or later <https://gnu.org/licenses/gpl.html>\n",
	"This is free software: you are free to change and redistribute it.\n",
	"There is NO WARRANTY, to the extent permitted by law."
);

#[derive(Debug, Parser)]
#[command(
	name = "cs2-demo-upgrade",
	version = VERSION,
	about = "Upgrade older CS2 demos to 1.41.5.5",
	args_conflicts_with_subcommands = true
)]
struct Cli {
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

	/// Worker threads to use (default: auto, up to 10; pass 1 for single-threaded)
	#[arg(short = 'j', long, value_name = "N")]
	threads: Option<std::num::NonZeroUsize>,

	#[arg(short = 'v', long)]
	verbose: bool,

	/// Emit newline-delimited JSON (NDJSON) events to stdout
	#[arg(long)]
	json: bool,
}

fn resolve_threads(requested: Option<std::num::NonZeroUsize>) -> usize {
	requested.map_or_else(
		|| {
			std::thread::available_parallelism()
				.map(std::num::NonZeroUsize::get)
				.unwrap_or(1)
				.min(10)
		},
		std::num::NonZeroUsize::get,
	)
}

#[derive(Debug, Subcommand)]
enum Command {
	/// Structurally check an existing demo without converting it
	Verify {
		#[arg(value_name = "DEMO")]
		demo: PathBuf,
	},
}

fn run_verify(path: &Path) -> Result<()> {
	let map = map_file(path)?;
	let demo = Demo::parse(&map).with_context(|| format!("parse {}", path.display()))?;
	let report = verify::run(&demo);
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
	report: UpgradeReport,
	convert_elapsed: Duration,
	verify_elapsed: Option<Duration>,
	total_elapsed: Duration,
}

fn convert_demo(
	input_path: &Path,
	out_path: &Path,
	verify: Verify,
	threads: usize,
	on_progress: &mut dyn FnMut(Progress),
) -> Result<ConvertedDemo> {
	let map = map_file(input_path)?;
	let demo = Demo::parse(&map).with_context(|| format!("parse {}", input_path.display()))?;

	let total_start = Instant::now();
	let (partial, file) = PartialFile::create(out_path)?;
	let writer = BufWriter::with_capacity(256 * 1024, file);

	let (writer, report) = convert::upgrade(&demo, writer, verify, threads, on_progress)?;
	drop(writer);
	let convert_elapsed = total_start.elapsed();

	let verify_elapsed = if verify == Verify::On {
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

	partial.commit()?;
	let total_elapsed = total_start.elapsed();

	Ok(ConvertedDemo {
		bytes_in: map.len() as u64,
		report,
		convert_elapsed,
		verify_elapsed,
		total_elapsed,
	})
}

fn convert_one_text(
	input_path: &Path,
	out_path: &Path,
	verify: Verify,
	threads: usize,
	verbose: bool,
	show_progress: bool,
) -> Result<String> {
	use std::fmt::Write as _;

	let mut progress_open = false;
	let mut on_progress = |p: Progress| {
		if !show_progress {
			return;
		}
		eprint!("\r{}: {}/{} frames", p.stage, p.done, p.total);
		if p.done == p.total {
			eprintln!();
			progress_open = false;
		} else {
			progress_open = true;
		}
	};

	let result = convert_demo(input_path, out_path, verify, threads, &mut on_progress);
	if progress_open {
		eprintln!();
	}
	let converted = result?;

	let mut out = String::new();
	let _ = writeln!(out, "Converted: {}", out_path.display());
	let _ = writeln!(
		out,
		"Patch {} -> {}; Size {:.2} -> {:.2} MiB",
		demo::format_patch(converted.report.patch_from),
		demo::format_patch(converted.report.patch_to as i32),
		converted.bytes_in as f64 / (1024.0 * 1024.0),
		converted.report.bytes_out as f64 / (1024.0 * 1024.0)
	);
	let _ = writeln!(out, "Time total: {:.2}s", converted.total_elapsed.as_secs_f64());

	if verbose {
		for line in collect_verbose_lines(&converted.report) {
			let _ = writeln!(out, "{line}");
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
	format_bench_timings(&mut out, &converted.report.timings, converted.verify_elapsed);
	for warning in collect_warnings(&converted.report) {
		let _ = writeln!(out, "warning: {warning}");
	}
	Ok(out)
}

fn convert_one_json(input_path: &Path, out_path: &Path, verify: Verify, threads: usize) -> Result<(), ()> {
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

	match convert_demo(input_path, out_path, verify, threads, &mut on_progress) {
		Ok(converted) => {
			json_out::emit(&Event::Done {
				input: &input_str,
				output: &output_str,
				patch_from: demo::format_patch(converted.report.patch_from),
				patch_to: demo::format_patch(converted.report.patch_to as i32),
				bytes_in: converted.bytes_in,
				bytes_out: converted.report.bytes_out,
				elapsed_ms: converted.total_elapsed.as_millis() as u64,
				warnings: collect_warnings(&converted.report),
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

	let verify = if cli.verify { Verify::On } else { Verify::Off };
	let threads = resolve_threads(cli.threads);
	if cli.json {
		return Ok(match convert_one_json(input_path, &out_path, verify, threads) {
			Ok(()) => ExitCode::SUCCESS,
			Err(()) => ExitCode::FAILURE,
		});
	}
	println!("{}", input_path.display());
	let summary = convert_one_text(input_path, &out_path, verify, threads, cli.verbose, true)?;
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

fn run_batch_json(jobs: &[BatchJob], verify: Verify, threads: usize, batch_workers: usize) -> ExitCode {
	if batch_workers == 1 {
		let mut failed = false;
		for job in jobs {
			if convert_one_json(&job.input, &job.output, verify, threads).is_err() {
				failed = true;
			}
		}
		return if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS };
	}

	use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

	let per_demo_threads = (threads / batch_workers).max(1);
	let next_idx = AtomicUsize::new(0);
	let failed = AtomicBool::new(false);

	std::thread::scope(|scope| {
		for _ in 0..batch_workers {
			scope.spawn(|| {
				loop {
					let idx = next_idx.fetch_add(1, Ordering::Relaxed);
					let Some(job) = jobs.get(idx) else {
						break;
					};
					if convert_one_json(&job.input, &job.output, verify, per_demo_threads).is_err() {
						failed.store(true, Ordering::Relaxed);
					}
				}
			});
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
	verify: Verify,
	threads: usize,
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
			match convert_one_text(&job.input, &job.output, verify, threads, verbose, true) {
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

	use std::sync::Mutex;
	use std::sync::atomic::{AtomicUsize, Ordering};

	let per_demo_threads = (threads / batch_workers).max(1);
	let next_idx = AtomicUsize::new(0);
	let done_count = AtomicUsize::new(0);
	let out_lock = Mutex::new(());
	let ok_count = AtomicUsize::new(0);
	let err_count = AtomicUsize::new(0);

	std::thread::scope(|scope| {
		for _ in 0..batch_workers {
			scope.spawn(|| {
				loop {
					let idx = next_idx.fetch_add(1, Ordering::Relaxed);
					let Some(job) = jobs.get(idx) else {
						break;
					};
					let res = convert_one_text(&job.input, &job.output, verify, per_demo_threads, verbose, false);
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

	let verify = if cli.verify { Verify::On } else { Verify::Off };
	let threads = resolve_threads(cli.threads);
	// Cap concurrent demos at 4 to keep mmap + heap RSS bounded while dividing the thread budget.
	let batch_workers = if jobs.len() > 1 && threads > 1 {
		threads.min(jobs.len()).min(4)
	} else {
		1
	};

	if cli.json {
		return Ok(run_batch_json(&jobs, verify, threads, batch_workers));
	}

	let batch_start = Instant::now();
	let (succeeded, failed) = run_batch_text(&jobs, verify, threads, batch_workers, cli.verbose);
	println!(
		"Batch done in {:.2}s: {succeeded} converted, {skipped} skipped, {failed} failed",
		batch_start.elapsed().as_secs_f64()
	);
	if failed > 0 {
		bail!("{failed} of {} demo(s) failed", jobs.len());
	}
	Ok(ExitCode::SUCCESS)
}

fn run(cli: Cli) -> Result<ExitCode> {
	if let Some(Command::Verify { demo }) = cli.command {
		run_verify(&demo)?;
		return Ok(ExitCode::SUCCESS);
	}

	if cli.inputs.is_empty() {
		bail!("no demo or folder specified; pass <DEMO_OR_DIR>... or `verify <DEMO>`");
	}
	for path in &cli.inputs {
		if !path.exists() {
			bail!("input path does not exist: {}", path.display());
		}
	}

	if cli.inputs.len() == 1 && !cli.inputs[0].is_dir() {
		run_single(&cli.inputs[0], &cli)
	} else {
		run_batch(&cli.inputs, &cli)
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
