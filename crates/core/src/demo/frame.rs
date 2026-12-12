use crate::demo::pb::{read_varint, write_varint};
use anyhow::{Context, Result, bail, ensure};
use std::borrow::Cow;

pub const MAGIC: &[u8; 8] = b"PBDEMS2\0";
pub const HEADER_LEN: usize = 16;

// EDemoCommands:
// https://github.com/SteamTracking/GameTracking-CS2/blob/8cd938ef20c91f76f668224a83cf3019353527ba/Protobufs/demo.proto
pub mod cmd {
	pub const STOP: u32 = 0;
	pub const FILE_HEADER: u32 = 1;
	pub const FILE_INFO: u32 = 2;
	pub const SYNC_TICK: u32 = 3;
	pub const SEND_TABLES: u32 = 4;
	pub const CLASS_INFO: u32 = 5;
	pub const STRING_TABLES: u32 = 6;
	pub const PACKET: u32 = 7;
	pub const SIGNON_PACKET: u32 = 8;
	pub const CONSOLE_CMD: u32 = 9;
	pub const CUSTOM_DATA: u32 = 10;
	pub const CUSTOM_DATA_CALLBACKS: u32 = 11;
	pub const USER_CMD: u32 = 12;
	pub const FULL_PACKET: u32 = 13;
	pub const SAVE_GAME: u32 = 14;
	pub const SPAWN_GROUPS: u32 = 15;
	pub const ANIMATION_DATA: u32 = 16;
	pub const ANIMATION_HEADER: u32 = 17;
	pub const RECOVERY: u32 = 18;
	pub const COMPRESSED: u32 = 64;

	pub fn name(cmd: u32) -> &'static str {
		const NAMES: [&str; 19] = [
			"DEM_Stop",
			"DEM_FileHeader",
			"DEM_FileInfo",
			"DEM_SyncTick",
			"DEM_SendTables",
			"DEM_ClassInfo",
			"DEM_StringTables",
			"DEM_Packet",
			"DEM_SignonPacket",
			"DEM_ConsoleCmd",
			"DEM_CustomData",
			"DEM_CustomDataCallbacks",
			"DEM_UserCmd",
			"DEM_FullPacket",
			"DEM_SaveGame",
			"DEM_SpawnGroups",
			"DEM_AnimationData",
			"DEM_AnimationHeader",
			"DEM_Recovery",
		];
		NAMES.get(cmd as usize).copied().unwrap_or("unknown")
	}
}

#[derive(Clone, Copy, Debug)]
pub struct Frame<'a> {
	pub index: usize,
	pub offset: usize,
	pub cmd: u32,
	pub compressed: bool,
	pub tick: u32,
	pub bytes: &'a [u8],
	pub payload: &'a [u8],
}

impl<'a> Frame<'a> {
	pub fn tick_i32(&self) -> i32 {
		self.tick as i32
	}

	pub fn name(&self) -> &'static str {
		cmd::name(self.cmd)
	}

	pub fn data(&self) -> Result<Cow<'a, [u8]>> {
		if !self.compressed {
			return Ok(Cow::Borrowed(self.payload));
		}
		snap::raw::Decoder::new()
			.decompress_vec(self.payload)
			.map(Cow::Owned)
			.with_context(|| format!("frame {} at {}: snappy decompress", self.index, self.offset))
	}

	#[must_use]
	pub fn decode_into<'b>(&'a self, decoder: &mut snap::raw::Decoder, buf: &'b mut Vec<u8>) -> Result<&'b [u8]>
	where
		'a: 'b,
	{
		if !self.compressed {
			return Ok(self.payload);
		}
		let need = snap::raw::decompress_len(self.payload)
			.with_context(|| format!("frame {} at {}: snappy decompress len", self.index, self.offset))?;
		if buf.len() < need {
			buf.resize(need, 0);
		}
		let n = decoder
			.decompress(self.payload, &mut buf[..need])
			.with_context(|| format!("frame {} at {}: snappy decompress", self.index, self.offset))?;
		buf.truncate(n);
		Ok(&buf[..n])
	}

	pub fn describe(&self) -> String {
		format!("frame {} ({}) tick {}", self.index, self.name(), self.tick_i32())
	}
}

pub(crate) fn frame_header(out: &mut Vec<u8>, cmd: u32, compressed: bool, tick: u32, size: usize) {
	let stored_cmd = cmd | if compressed { cmd::COMPRESSED } else { 0 };
	write_varint(out, u64::from(stored_cmd));
	write_varint(out, u64::from(tick));
	write_varint(out, size as u64);
}

pub(crate) fn parse_file_header(data: &[u8]) -> Result<(u32, u32)> {
	ensure!(data.len() >= HEADER_LEN, "file too small to be a CS2 demo");
	if &data[..8] != MAGIC {
		bail!("not a PBDEMS2 demo (magic {:02x?})", &data[..8]);
	}
	let file_info_offset = u32::from_le_bytes(data[8..12].try_into().unwrap());
	let spawn_groups_offset = u32::from_le_bytes(data[12..16].try_into().unwrap());
	Ok((file_info_offset, spawn_groups_offset))
}

pub(crate) fn read_frame(data: &[u8], start: usize, index: usize) -> Option<(Frame<'_>, usize)> {
	let mut pos = start;
	let raw_cmd = u32::try_from(read_varint(data, &mut pos)?).ok()?;
	let tick = u32::try_from(read_varint(data, &mut pos)?).ok()?;
	let size = usize::try_from(read_varint(data, &mut pos)?).ok()?;
	if data.len().checked_sub(pos)? < size {
		return None;
	}
	let end = pos + size;
	let frame = Frame {
		index,
		offset: start,
		cmd: raw_cmd & !cmd::COMPRESSED,
		compressed: raw_cmd & cmd::COMPRESSED != 0,
		tick,
		bytes: &data[start..end],
		payload: &data[pos..end],
	};
	Some((frame, end))
}

pub struct Demo<'a> {
	pub file_info_offset: u32,
	pub spawn_groups_offset: u32,
	pub frames: Vec<Frame<'a>>,
	// Truncated recordings leave incomplete trailing bytes after the last complete frame.
	pub tail: &'a [u8],
}

impl<'a> Demo<'a> {
	pub fn parse(data: &'a [u8]) -> Result<Self> {
		let (file_info_offset, spawn_groups_offset) = parse_file_header(data)?;

		let mut frames = Vec::new();
		let mut pos = HEADER_LEN;
		while pos < data.len() {
			let Some((frame, end)) = read_frame(data, pos, frames.len()) else {
				break;
			};
			frames.push(frame);
			pos = end;
		}

		Ok(Self {
			file_info_offset,
			spawn_groups_offset,
			frames,
			tail: &data[pos..],
		})
	}

	pub fn frame_at(&self, offset: u32) -> Option<&Frame<'a>> {
		let idx = self
			.frames
			.binary_search_by_key(&(offset as usize), |f| f.offset)
			.ok()?;
		Some(&self.frames[idx])
	}

	pub fn first(&self, cmd: u32) -> Option<&Frame<'a>> {
		self.frames.iter().find(|f| f.cmd == cmd)
	}
}
