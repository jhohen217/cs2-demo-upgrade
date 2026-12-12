use crate::codec::Schema;
use crate::convert::Verify;
#[cfg(feature = "bench-timings")]
use crate::convert::bench::BenchTimings;
use crate::convert::bench::{StageTimings, Timer};
use crate::convert::port_14089::{self, Port14089};
use crate::convert::port_14130::{self, Port14130};
use crate::convert::port_14155::{self, Port14155};
use crate::convert::progress::{self, Progress};
use crate::convert::schema_map::NamedSchema;
use crate::demo::{self, Demo, DemoWriter, Frame};
use anyhow::{Context, Result, ensure};
use std::io::{Seek, Write};
use std::ops::RangeInclusive;

const SUPPORTED_PATCHES: RangeInclusive<i32> = port_14089::SOURCE_FIRST..=port_14155::SOURCE_LAST;
pub const TARGET_PATCH: u32 = port_14155::TARGET_PATCH;

pub fn is_supported_patch(patch: i32) -> bool {
	SUPPORTED_PATCHES.contains(&patch)
}

#[derive(Debug)]
pub struct UpgradeReport {
	pub patch_from: i32,
	pub patch_to: u32,
	pub bytes_out: u64,
	pub port_14089: Option<port_14089::Report>,
	pub port_14130: Option<port_14130::Report>,
	pub port_14155: port_14155::Report,
	#[cfg(feature = "bench-timings")]
	pub timings: BenchTimings,
}

pub(crate) struct StreamFrame<'a> {
	pub(crate) source: &'a Frame<'a>,
	data: Option<Vec<u8>>,
	modified: bool,
	// A single ordinary entity message can stay decoded until the final encoder.
	// Intermediate protobuf payloads retain their original entity bytes.
	pub(crate) entities: Option<crate::codec::Decoded>,
	// Keep message edits alongside the decoded entities until the final wire write.
	pub(crate) stream: Option<demo::Stream>,
}

impl<'a> StreamFrame<'a> {
	fn from_source(source: &'a Frame<'a>) -> Self {
		Self {
			source,
			data: None,
			modified: false,
			entities: None,
			stream: None,
		}
	}

	pub(crate) fn packet_stream(cached: Option<demo::Stream>, cmd: u32, data: &[u8]) -> Result<demo::Stream> {
		match cached {
			Some(stream) => Ok(stream),
			None => demo::netmsg::split(demo::packet::stream(cmd, data)?),
		}
	}

	pub(crate) fn can_carry(cmd: u32, stream: &demo::Stream) -> bool {
		cmd == demo::cmd::PACKET
			&& stream.messages.iter().filter(|m| m.msg_type == demo::packet::msg::SVC_PACKET_ENTITIES).take(2).count() == 1
	}

	pub(crate) fn cmd(&self) -> u32 {
		self.source.cmd
	}

	pub(crate) fn index(&self) -> usize {
		self.source.index
	}

	fn describe(&self) -> String {
		self.source.describe()
	}

	// Decompresses at most once and caches the result across stages without marking the frame modified.
	pub(crate) fn data(&mut self) -> Result<&[u8]> {
		if self.data.is_none() {
			if !self.source.compressed {
				return Ok(self.source.payload);
			}
			self.data = Some(self.source.data()?.into_owned());
		}
		Ok(self.data.as_deref().unwrap())
	}

	pub(crate) fn take_or_decompress(&mut self) -> Result<Vec<u8>> {
		match self.data.take() {
			Some(bytes) => Ok(bytes),
			None => Ok(self.source.data()?.into_owned()),
		}
	}

	#[cfg(not(target_arch = "wasm32"))]
	pub(crate) fn restore_data(&mut self, data: Vec<u8>) {
		self.data = Some(data);
	}
}

pub(crate) enum StageAction {
	Pass,
	Replace(Vec<u8>),
	Drop,
}

pub(crate) trait Stage {
	fn process(&mut self, frame: &mut StreamFrame<'_>, timings: &mut StageTimings) -> Result<StageAction>;
}

fn apply_stage(stage: &mut impl Stage, sf: &mut StreamFrame<'_>, timings: &mut StageTimings) -> Result<bool> {
	let t = Timer::start();
	let action = stage.process(sf, timings).with_context(|| sf.describe())?;
	timings.add_total(t);
	match action {
		StageAction::Pass => Ok(true),
		StageAction::Replace(bytes) => {
			sf.data = Some(bytes);
			sf.modified = true;
			Ok(true)
		}
		StageAction::Drop => Ok(false),
	}
}

#[cfg(not(target_arch = "wasm32"))]
trait OutputWriter: Write + Seek + Send {}
#[cfg(not(target_arch = "wasm32"))]
impl<W: Write + Seek + Send> OutputWriter for W {}

#[cfg(target_arch = "wasm32")]
trait OutputWriter: Write + Seek {}
#[cfg(target_arch = "wasm32")]
impl<W: Write + Seek> OutputWriter for W {}

#[cfg(not(target_arch = "wasm32"))]
pub fn upgrade<W: Write + Seek + Send>(
	src: &Demo<'_>,
	out: W,
	verify: Verify,
	threads: usize,
	on_progress: &mut dyn FnMut(Progress),
) -> Result<(W, UpgradeReport)> {
	upgrade_inner(src, out, verify, threads, on_progress)
}

#[cfg(target_arch = "wasm32")]
pub fn upgrade<W: Write + Seek>(
	src: &Demo<'_>,
	out: W,
	verify: Verify,
	threads: usize,
	on_progress: &mut dyn FnMut(Progress),
) -> Result<(W, UpgradeReport)> {
	upgrade_inner(src, out, verify, threads, on_progress)
}

fn upgrade_inner<W: OutputWriter>(
	src: &Demo<'_>,
	out: W,
	verify: Verify,
	threads: usize,
	on_progress: &mut dyn FnMut(Progress),
) -> Result<(W, UpgradeReport)> {
	#[cfg(feature = "bench-timings")]
	let total_timer = Timer::start();
	#[cfg(feature = "bench-timings")]
	let setup_timer = Timer::start();

	let patch_from = demo::patch_version(src)?;
	ensure!(
		SUPPORTED_PATCHES.contains(&patch_from),
		"unsupported demo patch {}: supported range is {}..={}",
		demo::format_patch(patch_from),
		demo::format_patch(*SUPPORTED_PATCHES.start()),
		demo::format_patch(*SUPPORTED_PATCHES.end())
	);

	let source_schema = Schema::from_demo(src)?;
	let source_named = NamedSchema::from_schema(&source_schema)?;

	let run_14089 = patch_from <= port_14089::SOURCE_LAST;
	let run_14130 = patch_from <= port_14130::SOURCE_LAST;

	let target_14089 = if run_14089 {
		Some(port_14089::TargetBundle::get()?)
	} else {
		None
	};
	let (downstream_schema, downstream_named) = match target_14089 {
		Some(t) => (&t.schema, &t.named),
		None => (&source_schema, &source_named),
	};

	let mut stage_14089 = match target_14089 {
		Some(t) => Some(Port14089::new(t, &source_schema, &source_named, verify)?),
		None => None,
	};
	let mut stage_14130 = if run_14130 {
		Some(Port14130::new(downstream_schema, downstream_named)?)
	} else {
		None
	};
	let target_14155 = port_14155::TargetBundle::get()?;
	let mut stage_14155 = Port14155::new(target_14155, downstream_schema, downstream_named, src, verify)?;

	let mut writer = DemoWriter::new(out, src.file_info_offset, src.spawn_groups_offset)?;
	let total_frames = src.frames.len();

	#[cfg(feature = "bench-timings")]
	let setup_ns = setup_timer.elapsed_ns();
	let mut t_14089 = StageTimings::default();
	let mut t_14130 = StageTimings::default();
	let mut t_14155 = StageTimings::default();

	let (report_14089, report_14130, report_14155, parallel_compress_ns) = {
		#[cfg(not(target_arch = "wasm32"))]
		if threads > 1 {
			let (r0, r1, r2, w_timings) = run_parallel(
				src,
				&mut writer,
				stage_14089,
				stage_14130,
				stage_14155,
				threads,
				on_progress,
				&mut t_14089,
				&mut t_14130,
				&mut t_14155,
			)?;
			t_14155.add_assign(&w_timings.stage);
			#[cfg(feature = "bench-timings")]
			let comp_ns = w_timings.compress_ns;
			#[cfg(not(feature = "bench-timings"))]
			let comp_ns = 0u64;
			(r0, r1, r2, comp_ns)
		} else {
			run_single_threaded(
				src,
				&mut writer,
				&mut stage_14089,
				&mut stage_14130,
				&mut stage_14155,
				on_progress,
				&mut t_14089,
				&mut t_14130,
				&mut t_14155,
			)?;
			(
				stage_14089.map(Port14089::finish).transpose()?,
				stage_14130.map(Port14130::finish).transpose()?,
				stage_14155.finish()?,
				0u64,
			)
		}
		#[cfg(target_arch = "wasm32")]
		{
			let _ = threads;
			run_single_threaded(
				src,
				&mut writer,
				&mut stage_14089,
				&mut stage_14130,
				&mut stage_14155,
				on_progress,
				&mut t_14089,
				&mut t_14130,
				&mut t_14155,
			)?;
			(
				stage_14089.map(Port14089::finish).transpose()?,
				stage_14130.map(Port14130::finish).transpose()?,
				stage_14155.finish()?,
				0u64,
			)
		}
	};
	let _ = parallel_compress_ns;

	progress::emit(on_progress, "upgrade", total_frames, total_frames);
	writer.write_tail(src.tail)?;
	#[cfg(feature = "bench-timings")]
	let (compress_ns, disk_write_ns) = {
		let (w_comp, w_disk) = writer.timings();
		(w_comp + parallel_compress_ns, w_disk)
	};
	let (out, bytes_out) = writer.finish()?;

	Ok((
		out,
		UpgradeReport {
			patch_from,
			patch_to: TARGET_PATCH,
			bytes_out,
			port_14089: report_14089,
			port_14130: report_14130,
			port_14155: report_14155,
			#[cfg(feature = "bench-timings")]
			timings: BenchTimings {
				setup_ns,
				stage_14089: t_14089,
				stage_14130: t_14130,
				stage_14155: t_14155,
				compress_ns,
				disk_write_ns,
				total_ns: total_timer.elapsed_ns(),
			},
		},
	))
}

#[allow(clippy::too_many_arguments)]
fn run_single_threaded<W: Write + Seek>(
	src: &Demo<'_>,
	writer: &mut DemoWriter<W>,
	stage_14089: &mut Option<Port14089<'_>>,
	stage_14130: &mut Option<Port14130<'_>>,
	stage_14155: &mut Port14155<'_>,
	on_progress: &mut dyn FnMut(Progress),
	t_14089: &mut StageTimings,
	t_14130: &mut StageTimings,
	t_14155: &mut StageTimings,
) -> Result<()> {
	let total_frames = src.frames.len();
	for frame in &src.frames {
		progress::emit(on_progress, "upgrade", frame.index, total_frames);
		let mut sf = StreamFrame::from_source(frame);

		if let Some(s) = stage_14089
			&& !apply_stage(s, &mut sf, t_14089)?
		{
			continue;
		}
		if let Some(s) = stage_14130
			&& !apply_stage(s, &mut sf, t_14130)?
		{
			continue;
		}
		if !apply_stage(stage_14155, &mut sf, t_14155)? {
			continue;
		}

		if sf.modified {
			let payload = sf.data.as_deref().unwrap_or(sf.source.payload);
			writer.write(
				Some(sf.source),
				sf.source.cmd,
				sf.source.compressed,
				sf.source.tick,
				payload,
			)?;
		} else {
			writer.copy(sf.source)?;
		}
	}
	Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn run_parallel<W: Write + Seek + Send>(
	src: &Demo<'_>,
	writer: &mut DemoWriter<W>,
	stage_14089: Option<Port14089<'_>>,
	stage_14130: Option<Port14130<'_>>,
	stage_14155: Port14155<'_>,
	threads: usize,
	on_progress: &mut dyn FnMut(Progress),
	t_14089: &mut StageTimings,
	t_14130: &mut StageTimings,
	t_14155: &mut StageTimings,
) -> Result<(
	Option<port_14089::Report>,
	Option<port_14130::Report>,
	port_14155::Report,
	port_14155::WriterTimings,
)> {
	use crate::convert::pool::WorkerPool;
	use std::sync::mpsc::sync_channel;

	const CHANNEL_CAP: usize = 64;
	const WRITER_QUEUE_CAP: usize = 8;
	let total_frames = src.frames.len();
	// Budget active threads. Stage callers wait while their Rayon pools run, staying within `threads`.
	let upstream = usize::from(stage_14089.is_some()) + usize::from(stage_14130.is_some());
	let pool_budget = threads.saturating_sub(2 + upstream);
	let ag2_threads = (1 + pool_budget.div_ceil(2)).clamp(1, 6);
	let encode_threads = (1 + pool_budget / 2).clamp(1, 4);
	let ag2_pool = WorkerPool::new(ag2_threads)?;
	let target_14155 = port_14155::TargetBundle::get()?;

	std::thread::scope(|scope| {
		let mut rx: Option<std::sync::mpsc::Receiver<StreamFrame<'_>>> = None;

		let handle_14089 = if let Some(mut s14089) = stage_14089 {
			let (tx, next_rx) = sync_channel::<StreamFrame<'_>>(CHANNEL_CAP);
			rx = Some(next_rx);
			let frames = &src.frames;
			Some(scope.spawn(move || -> Result<(port_14089::Report, StageTimings)> {
				let mut timings = StageTimings::default();
				for frame in frames {
					let mut sf = StreamFrame::from_source(frame);
					if apply_stage(&mut s14089, &mut sf, &mut timings)? && tx.send(sf).is_err() {
						break;
					}
				}
				drop(tx);
				Ok((s14089.finish()?, timings))
			}))
		} else {
			None
		};

		let handle_14130 = if let Some(mut s14130) = stage_14130 {
			let prev_rx = rx.take();
			let (tx, next_rx) = sync_channel::<StreamFrame<'_>>(CHANNEL_CAP);
			rx = Some(next_rx);
			let frames = &src.frames;
			Some(scope.spawn(move || -> Result<(port_14130::Report, StageTimings)> {
				let mut timings = StageTimings::default();
				if let Some(prev_rx) = prev_rx {
					for mut sf in prev_rx {
						if apply_stage(&mut s14130, &mut sf, &mut timings)? && tx.send(sf).is_err() {
							break;
						}
					}
				} else {
					for frame in frames {
						let mut sf = StreamFrame::from_source(frame);
						if apply_stage(&mut s14130, &mut sf, &mut timings)? && tx.send(sf).is_err() {
							break;
						}
					}
				}
				drop(tx);
				Ok((s14130.finish()?, timings))
			}))
		} else {
			None
		};

		// Dedicated background writer + parallel encoder/compressor stage.
		let (writer_tx, writer_rx) = sync_channel::<port_14155::WriterItem<'_>>(WRITER_QUEUE_CAP);
		let handle_writer = scope.spawn(move || -> Result<port_14155::WriterTimings> {
			let encode_pool = WorkerPool::new(encode_threads)?;
			let mut w_timings = port_14155::WriterTimings::default();
			for item in writer_rx {
				port_14155::run_writer_batch(item, writer, &encode_pool, target_14155, &mut w_timings)?;
			}
			Ok(w_timings)
		});

		let mut windowed = port_14155::Windowed14155::new(stage_14155);
		let mut stage_err: Option<anyhow::Error> = None;

		if let Some(in_rx) = rx {
			for mut sf in &in_rx {
				progress::emit(on_progress, "upgrade", sf.index(), total_frames);
				if let Err(err) = windowed.process_frame(&mut sf, &ag2_pool, &writer_tx, t_14155) {
					stage_err = Some(err.context(sf.describe()));
					break;
				}
			}
			drop(in_rx);
		} else {
			for frame in &src.frames {
				progress::emit(on_progress, "upgrade", frame.index, total_frames);
				let mut sf = StreamFrame::from_source(frame);
				if let Err(err) = windowed.process_frame(&mut sf, &ag2_pool, &writer_tx, t_14155) {
					stage_err = Some(err.context(sf.describe()));
					break;
				}
			}
		}

		if stage_err.is_none()
			&& let Err(err) = windowed.flush(&ag2_pool, &writer_tx, t_14155)
		{
			stage_err = Some(err);
		}
		drop(writer_tx);

		let res_writer = handle_writer.join().expect("writer worker panicked");
		let res_14089 = handle_14089
			.map(|h| h.join().expect("port_14089 worker panicked"))
			.transpose();
		let res_14130 = handle_14130
			.map(|h| h.join().expect("port_14130 worker panicked"))
			.transpose();

		// Check writer error before stage_err so a disk/encode failure isn't masked by "writer worker terminated early".
		let writer_timings = res_writer?;
		if let Some(err) = stage_err {
			return Err(err);
		}
		let report_14089 = match res_14089? {
			Some((rep, tim)) => {
				*t_14089 = tim;
				Some(rep)
			}
			None => None,
		};
		let report_14130 = match res_14130? {
			Some((rep, tim)) => {
				*t_14130 = tim;
				Some(rep)
			}
			None => None,
		};
		let report_14155 = windowed.finish()?;
		Ok((report_14089, report_14130, report_14155, writer_timings))
	})
}
