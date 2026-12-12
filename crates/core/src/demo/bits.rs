use anyhow::{Result, bail, ensure};

#[derive(Clone)]
pub struct BitReader<'a> {
	buf: &'a [u8],
	pos: usize,
	len: usize,
}

impl<'a> BitReader<'a> {
	pub fn new(buf: &'a [u8]) -> Self {
		Self {
			buf,
			pos: 0,
			len: buf.len() * 8,
		}
	}

	pub fn position(&self) -> usize {
		self.pos
	}

	pub fn data(&self) -> &'a [u8] {
		self.buf
	}

	pub fn bits_left(&self) -> usize {
		self.len - self.pos
	}

	// Loads an 8-byte little-endian window shifted to `pos`, giving at least 57 valid bits.
	#[inline]
	fn peek(&self) -> u64 {
		let byte = self.pos >> 3;
		let word = match self.buf.get(byte..byte + 8) {
			Some(slice) => u64::from_le_bytes(slice.try_into().unwrap()),
			None => {
				let mut tmp = [0u8; 8];
				let rest = self.buf.get(byte..).unwrap_or(&[]);
				tmp[..rest.len()].copy_from_slice(rest);
				u64::from_le_bytes(tmp)
			}
		};
		word >> (self.pos & 7)
	}

	#[inline]
	pub fn peek_bits56(&self, n: u32) -> u64 {
		debug_assert!(n <= 56);
		self.peek() & ((1u64 << n) - 1)
	}

	#[inline]
	pub fn peek_bits(&self, n: u32) -> u32 {
		debug_assert!(n <= 32);
		(self.peek() & ((1u64 << n) - 1)) as u32
	}

	#[inline]
	pub fn read_bits(&mut self, n: u32) -> Result<u32> {
		debug_assert!(n <= 32);
		ensure!(self.bits_left() >= n as usize, "bit stream overrun");
		let value = self.peek() & ((1u64 << n) - 1);
		self.pos += n as usize;
		Ok(value as u32)
	}

	pub fn read_bit(&mut self) -> Result<bool> {
		Ok(self.read_bits(1)? == 1)
	}

	pub fn read_u64(&mut self, n: u32) -> Result<u64> {
		debug_assert!(n <= 64);
		if n <= 32 {
			return Ok(u64::from(self.read_bits(n)?));
		}
		let low = u64::from(self.read_bits(32)?);
		let high = u64::from(self.read_bits(n - 32)?);
		Ok(low | (high << 32))
	}

	// Source 2 ReadUBitVar: 6 bits where bits 4..=5 choose 0, 4, 8, or 28 extension bits.
	pub fn read_ubitvar(&mut self) -> Result<u32> {
		let v = self.read_bits(6)?;
		Ok(match v & 0x30 {
			0x10 => (v & 0x0f) | (self.read_bits(4)? << 4),
			0x20 => (v & 0x0f) | (self.read_bits(8)? << 4),
			0x30 => (v & 0x0f) | (self.read_bits(28)? << 4),
			_ => v,
		})
	}

	pub fn read_varint32(&mut self) -> Result<u32> {
		let mut out = 0u32;
		for i in 0..5 {
			let b = self.read_bits(8)?;
			out |= (b & 0x7f) << (7 * i);
			if b & 0x80 == 0 {
				return Ok(out);
			}
		}
		bail!("varint32 longer than 5 bytes")
	}

	pub fn read_bytes(&mut self, n: usize) -> Result<Vec<u8>> {
		let mut out = Vec::new();
		self.read_bytes_into(n, &mut out)?;
		Ok(out)
	}

	pub fn read_bytes_into(&mut self, n: usize, out: &mut Vec<u8>) -> Result<()> {
		// Divide instead of multiplying `n * 8` so oversized counts cannot wrap on wasm32.
		ensure!(n <= self.bits_left() / 8, "bit stream overrun reading {n} bytes");
		if self.pos & 7 == 0 {
			let start = self.pos >> 3;
			self.pos += n * 8;
			out.extend_from_slice(&self.buf[start..start + n]);
			return Ok(());
		}

		out.reserve(n);
		let mut left = n;
		while left >= 7 {
			out.extend_from_slice(&self.peek().to_le_bytes()[..7]);
			self.pos += 56;
			left -= 7;
		}
		for _ in 0..left {
			out.push(self.peek() as u8);
			self.pos += 8;
		}
		Ok(())
	}

	pub fn skip(&mut self, n: usize) -> Result<()> {
		ensure!(self.bits_left() >= n, "bit stream overrun skipping {n} bits");
		self.pos += n;
		Ok(())
	}

	pub fn seek(&mut self, pos: usize) {
		self.pos = pos.min(self.len);
	}
}

#[derive(Default, Clone)]
pub struct BitWriter {
	buf: Vec<u8>,
	acc: u64,
	// Held bits in `acc`, always < 32 between calls; upper bits above `held` are zero.
	held: u32,
}

impl BitWriter {
	pub fn new() -> Self {
		Self::default()
	}

	pub fn with_capacity(bytes: usize) -> Self {
		Self {
			buf: Vec::with_capacity(bytes),
			..Self::default()
		}
	}

	pub fn bits_written(&self) -> usize {
		self.buf.len() * 8 + self.held as usize
	}

	#[inline]
	pub fn clear(&mut self) {
		self.buf.clear();
		self.acc = 0;
		self.held = 0;
	}

	#[inline]
	pub fn finish_slice(&mut self) -> &[u8] {
		let tail = self.held.div_ceil(8) as usize;
		if tail > 0 {
			self.buf.extend_from_slice(&self.acc.to_le_bytes()[..tail]);
			self.acc = 0;
			self.held = 0;
		}
		&self.buf
	}

	#[inline]
	pub fn write_bits(&mut self, value: u32, n: u32) {
		debug_assert!(n <= 32);
		self.acc |= (u64::from(value) & ((1u64 << n) - 1)) << self.held;
		self.held += n;
		if self.held >= 32 {
			self.buf.extend_from_slice(&(self.acc as u32).to_le_bytes());
			self.acc >>= 32;
			self.held -= 32;
		}
	}

	pub fn write_bit(&mut self, bit: bool) {
		self.write_bits(u32::from(bit), 1);
	}

	pub fn write_u64(&mut self, value: u64, n: u32) {
		debug_assert!(n <= 64);
		if n <= 32 {
			self.write_bits(value as u32, n);
		} else {
			self.write_bits(value as u32, 32);
			self.write_bits((value >> 32) as u32, n - 32);
		}
	}

	pub fn write_ubitvar(&mut self, v: u32) {
		let (tag, ext) = match v {
			0..=0x0f => return self.write_bits(v, 6),
			0x10..=0xff => (0x10, 4),
			0x100..=0xfff => (0x20, 8),
			_ => (0x30, 28),
		};
		self.write_bits((v & 0x0f) | tag, 6);
		self.write_bits(v >> 4, ext);
	}

	pub fn write_varint32(&mut self, v: u32) {
		self.write_varint64(u64::from(v));
	}

	pub fn write_varint64(&mut self, mut v: u64) {
		while v >= 0x80 {
			self.write_bits((v as u32 & 0x7f) | 0x80, 8);
			v >>= 7;
		}
		self.write_bits(v as u32, 8);
	}

	pub fn write_bytes(&mut self, bytes: &[u8]) {
		if self.held == 0 {
			self.buf.extend_from_slice(bytes);
			return;
		}

		self.buf.reserve(bytes.len() + 8);
		let (chunks, tail) = bytes.as_chunks::<8>();
		let h = self.held;
		let rem = 64 - h;
		let mut a = self.acc;
		for chunk in chunks {
			let word = u64::from_le_bytes(*chunk);
			self.buf.extend_from_slice(&(a | (word << h)).to_le_bytes());
			a = word >> rem;
		}
		self.acc = a;
		for &b in tail {
			self.write_bits(u32::from(b), 8);
		}
	}

	pub fn copy_bits(&mut self, src: &[u8], start: usize, n: usize) {
		if self.held == 0 && start & 7 == 0 && n & 7 == 0 {
			self.buf.extend_from_slice(&src[start / 8..(start + n) / 8]);
			return;
		}
		if start & 7 == 0 && n >= 64 {
			let full_bytes = n / 8;
			self.write_bytes(&src[start / 8..start / 8 + full_bytes]);
			let rem_bits = (n & 7) as u32;
			if rem_bits > 0 {
				let mut reader = BitReader::new(src);
				reader.seek(start + full_bytes * 8);
				self.write_bits(reader.peek_bits(rem_bits), rem_bits);
			}
			return;
		}

		let mut reader = BitReader::new(src);
		reader.seek(start);
		let mut left = n;
		while left > 0 {
			let take = left.min(56) as u32;
			self.write_u64(reader.peek(), take);
			reader.pos += take as usize;
			left -= take as usize;
		}
	}

	pub fn finish(mut self) -> Vec<u8> {
		let tail = self.held.div_ceil(8) as usize;
		self.buf.extend_from_slice(&self.acc.to_le_bytes()[..tail]);
		self.buf
	}
}
