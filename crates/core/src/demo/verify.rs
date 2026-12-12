use crate::demo::packet::{self, field, msg};
use crate::demo::pb::{self, Value};
use crate::demo::{Demo, Frame, Stream, cmd, netmsg};
use anyhow::{Context, Result, bail};

const MAX_ERRORS: usize = 50;

#[derive(Default, Debug)]
pub struct Report {
	pub frames: usize,
	pub packets: usize,
	pub messages: usize,
	pub errors: Vec<String>,
	pub warnings: Vec<String>,
	pub header_protocol: Option<i32>,
	pub server_info_protocol: Option<i32>,
}

impl Report {
	pub fn ok(&self) -> bool {
		self.errors.is_empty()
	}

	fn error(&mut self, msg: String) {
		if self.errors.len() < MAX_ERRORS {
			self.errors.push(msg);
		}
	}

	fn merge(&mut self, found: Report) {
		self.packets += found.packets;
		self.messages += found.messages;
		self.header_protocol = found.header_protocol.or(self.header_protocol);
		self.server_info_protocol = found.server_info_protocol.or(self.server_info_protocol);
		self.warnings.extend(found.warnings);
		for err in found.errors {
			self.error(err);
		}
	}
}

#[derive(Clone, Copy)]
enum Kind {
	Varint,
	Fixed32,
	Str,
	Bytes,
	Message(Shape),
}

type Shape = &'static [(u32, Kind)];

use Kind::*;

// CDemo* and CGameInfo message shapes:
// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/demo.proto
const FILE_HEADER: Shape = &[
	(1, Str),
	(2, Varint),
	(3, Str),
	(4, Str),
	(5, Str),
	(6, Str),
	(7, Varint),
	(8, Varint),
	(9, Varint),
	(10, Str),
	(11, Str),
	(12, Str),
	(13, Varint),
	(14, Str),
	(15, Varint),
];
const PLAYER_INFO: Shape = &[(1, Str), (2, Str), (3, Varint), (4, Varint), (5, Varint)];
const HERO_SELECT_EVENT: Shape = &[(1, Varint), (2, Varint), (3, Varint)];
const DOTA_GAME_INFO: Shape = &[
	(1, Varint),
	(2, Varint),
	(3, Varint),
	(4, Message(PLAYER_INFO)),
	(5, Varint),
	(6, Message(HERO_SELECT_EVENT)),
	(7, Varint),
	(8, Varint),
	(9, Str),
	(10, Str),
	(11, Varint),
];
const CS_GAME_INFO: Shape = &[(1, Varint)];
const GAME_INFO: Shape = &[(4, Message(DOTA_GAME_INFO)), (5, Message(CS_GAME_INFO))];
const FILE_INFO: Shape = &[(1, Fixed32), (2, Varint), (3, Varint), (4, Message(GAME_INFO))];
const SEND_TABLES: Shape = &[(1, Bytes)];
const CLASS_T: Shape = &[(1, Varint), (2, Str), (3, Str)];
const CLASS_INFO: Shape = &[(1, Message(CLASS_T))];
const ITEMS_T: Shape = &[(1, Str), (2, Bytes)];
const TABLE_T: Shape = &[(1, Str), (2, Message(ITEMS_T)), (3, Message(ITEMS_T)), (4, Varint)];
const STRING_TABLES: Shape = &[(1, Message(TABLE_T))];
const SPAWN_GROUPS: Shape = &[(3, Bytes)];
const PACKET: Shape = &[(3, Bytes)];
const FULL_PACKET: Shape = &[(1, Message(STRING_TABLES)), (2, Message(PACKET))];

// CSVCMsg_GameSessionConfiguration:
// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/networkbasetypes.proto
const SESSION_CONFIG: Shape = &[
	(1, Varint),
	(2, Varint),
	(3, Varint),
	(4, Varint),
	(5, Varint),
	(6, Varint),
	(7, Varint),
	(8, Fixed32),
	(9, Str),
	(10, Str),
	(11, Str),
	(12, Str),
	(13, Str),
	(14, Bytes),
	(15, Varint),
	(16, Varint),
	(17, Str),
	(18, Str),
	(19, Varint),
];

// CSVCMsg_ServerInfo:
// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/netmessages.proto
const SERVER_INFO: Shape = &[
	(1, Varint),
	(2, Varint),
	(3, Varint),
	(4, Varint),
	(6, Varint),
	(10, Varint),
	(11, Varint),
	(12, Varint),
	(13, Fixed32),
	(14, Str),
	(15, Str),
	(16, Str),
	(17, Str),
	(18, Str),
	(19, Message(SESSION_CONFIG)),
	(20, Bytes),
];

fn check_shape(bytes: &[u8], shape: Shape) -> Result<()> {
	for field in pb::fields(bytes) {
		let field = field?;
		let Some(&(_, kind)) = shape.iter().find(|(n, _)| *n == field.number) else {
			continue;
		};
		match (kind, field.value) {
			(Varint, Value::Varint(_)) | (Fixed32, Value::Fixed32(_)) | (Bytes, Value::Len(_)) => {}
			(Str, Value::Len(s)) => {
				std::str::from_utf8(s).with_context(|| format!("field {}: invalid UTF-8", field.number))?;
			}
			(Message(inner), Value::Len(m)) => {
				check_shape(m, inner).with_context(|| format!("field {}", field.number))?;
			}
			_ => bail!("field {} has wrong wire type ({})", field.number, field.value.wire()),
		}
	}
	Ok(())
}

fn frame_shape(frame_cmd: u32) -> Option<Shape> {
	Some(match frame_cmd {
		cmd::FILE_HEADER => FILE_HEADER,
		cmd::FILE_INFO => FILE_INFO,
		cmd::SEND_TABLES => SEND_TABLES,
		cmd::CLASS_INFO => CLASS_INFO,
		cmd::STRING_TABLES => STRING_TABLES,
		cmd::SPAWN_GROUPS => SPAWN_GROUPS,
		cmd::FULL_PACKET => FULL_PACKET,
		cmd::PACKET | cmd::SIGNON_PACKET => PACKET,
		_ => return None,
	})
}

fn int32_field(bytes: &[u8], number: u32) -> Result<Option<i32>> {
	Ok(pb::get_varint(bytes, number)?.map(pb::int32))
}

fn inspect(frame: &Frame<'_>, data: &[u8], stream: Option<Result<&Stream, &anyhow::Error>>) -> Report {
	let mut report = Report::default();
	if let Some(shape) = frame_shape(frame.cmd)
		&& let Err(err) = check_shape(data, shape)
	{
		report.error(format!("{}: protobuf: {err:#}", frame.describe()));
		return report;
	}

	if frame.cmd == cmd::FILE_HEADER {
		match int32_field(data, field::FILE_HEADER_PATCH_VERSION) {
			Ok(version) => report.header_protocol = Some(version.unwrap_or(0)),
			Err(err) => report.error(format!("{}: DEM_FileHeader: {err:#}", frame.describe())),
		}
	}

	let Some(stream) = stream.filter(|_| packet::carries_messages(frame.cmd)) else {
		return report;
	};
	report.packets += 1;
	let stream = match stream {
		Ok(s) => s,
		Err(err) => {
			report.error(format!("{}: {err:#}", frame.describe()));
			return report;
		}
	};

	report.messages += stream.messages.len();
	for msg in stream.messages.iter().filter(|m| m.msg_type == msg::SVC_SERVER_INFO) {
		match check_shape(&msg.payload, SERVER_INFO)
			.and_then(|()| int32_field(&msg.payload, field::SERVER_INFO_PROTOCOL))
		{
			Ok(protocol) => report.server_info_protocol = Some(protocol.unwrap_or(0)),
			Err(err) => report.error(format!("{}: svc_ServerInfo: {err:#}", frame.describe())),
		}
	}
	report
}

struct Checker {
	report: Report,
}

impl Checker {
	fn new(demo: &Demo<'_>) -> Self {
		let mut report = Report {
			frames: demo.frames.len(),
			..Default::default()
		};
		if !demo.tail.is_empty() {
			report
				.warnings
				.push(format!("{} bytes after the last complete frame", demo.tail.len()));
		}

		for (label, offset, expected_cmd) in [
			("file_info offset", demo.file_info_offset, cmd::FILE_INFO),
			("spawn_groups offset", demo.spawn_groups_offset, cmd::SPAWN_GROUPS),
		] {
			match demo.frame_at(offset) {
				Some(f) if f.cmd == expected_cmd => {}
				Some(f) => report.error(format!(
					"{label} {offset} points at {}, expected {}",
					f.name(),
					cmd::name(expected_cmd)
				)),
				None if offset == 0 => report.warnings.push(format!("{label} is 0")),
				None => report.error(format!("{label} {offset} is not a frame start")),
			}
		}

		// Completed recordings end with DEM_Stop followed only by DEM_SpawnGroups and DEM_FileInfo.
		match demo.frames.iter().position(|f| f.cmd == cmd::STOP) {
			None => report.warnings.push("no DEM_Stop (recording did not finish)".into()),
			Some(stop_idx) => {
				if let Some(extra) = demo.frames[stop_idx + 1..]
					.iter()
					.find(|f| !matches!(f.cmd, cmd::SPAWN_GROUPS | cmd::FILE_INFO))
				{
					report.warnings.push(format!("{} after DEM_Stop", extra.name()));
				}
			}
		}

		Self { report }
	}

	fn add(&mut self, found: Report) {
		self.report.merge(found);
	}

	fn finish(mut self, map_pair: Option<(i32, i32)>) -> Report {
		if self.report.header_protocol.is_none() {
			self.report.error("no DEM_FileHeader".into());
		}
		if self.report.server_info_protocol.is_none() {
			self.report.error("no svc_ServerInfo".into());
		}
		if let (Some(header), Some(server_info)) = (self.report.header_protocol, self.report.server_info_protocol)
			&& header != server_info
			&& map_pair != Some((header, server_info))
		{
			self.report.error(format!(
				"header patch_version {header} != ServerInfo protocol {server_info}"
			));
		}
		self.report
	}
}

fn verify_slice(frames: &[Frame<'_>]) -> Report {
	let mut report = Report::default();
	let mut dec = snap::raw::Decoder::new();
	let mut buf = Vec::new();
	for frame in frames {
		let data = match frame.decode_into(&mut dec, &mut buf) {
			Ok(d) => d,
			Err(err) => {
				report.error(format!("{}: {err:#}", frame.describe()));
				continue;
			}
		};
		let stream =
			packet::carries_messages(frame.cmd).then(|| packet::stream(frame.cmd, data).and_then(netmsg::split));
		report.merge(inspect(frame, data, stream.as_ref().map(Result::as_ref)));
	}
	report
}

pub fn run(demo: &Demo<'_>) -> Report {
	run_checked(demo, None)
}

/// The caller must validate this exact pair against the map compatibility table.
/// All other structural and packet checks remain mandatory.
pub fn run_for_map_copy(demo: &Demo<'_>, patch: i32, protocol: i32) -> Report {
	run_checked(demo, Some((patch, protocol)))
}

fn run_checked(demo: &Demo<'_>, map_pair: Option<(i32, i32)>) -> Report {
	let mut checker = Checker::new(demo);
	#[cfg(not(target_arch = "wasm32"))]
	{
		let workers = std::thread::available_parallelism()
			.map_or(1, std::num::NonZeroUsize::get)
			.min(8);
		if workers > 1 && demo.frames.len() >= 256 {
			let chunk_size = demo.frames.len().div_ceil(workers);
			let reports = std::thread::scope(|scope| {
				let handles: Vec<_> = demo
					.frames
					.chunks(chunk_size)
					.map(|chunk| scope.spawn(move || verify_slice(chunk)))
					.collect();
				handles
					.into_iter()
					.map(|h| h.join().expect("verify worker panicked"))
					.collect::<Vec<_>>()
			});
			for rep in reports {
				checker.add(rep);
			}
			return checker.finish(map_pair);
		}
	}
	checker.add(verify_slice(&demo.frames));
	checker.finish(map_pair)
}
