//! Let the verifier consume bytes already written to the temporary file. Send lengths,
//! not copies of the data. The only seeks are the two at final header patch time.
use anyhow::{Result, ensure};
use cs2_demo_upgrade_core::convert::port_14155;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::mpsc::{Receiver, Sender, channel};

pub(super) struct Output {
	file: File,
	notify: Option<Sender<usize>>,
}

struct Input {
	file: File,
	ready: Receiver<usize>,
	available: usize,
}

impl Write for Output {
	fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
		let n = self.file.write(bytes)?;
		if let Some(tx) = &self.notify {
			// The verifier may have already returned a more useful error.
			let _ = tx.send(n);
		}
		Ok(n)
	}
	fn flush(&mut self) -> io::Result<()> {
		self.file.flush()
	}
}

impl Seek for Output {
	fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
		self.notify.take();
		self.file.seek(pos)
	}
}

impl Read for Input {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		if buf.is_empty() {
			return Ok(0);
		}
		while self.available == 0 {
			let Ok(n) = self.ready.recv() else { return Ok(0) };
			self.available = n;
		}
		let n = buf.len().min(self.available);
		self.file.read_exact(&mut buf[..n])?;
		self.available -= n;
		Ok(n)
	}
}

pub(super) fn run<T>(
	file: File,
	reader: Option<File>,
	write: impl FnOnce(Output) -> Result<T>,
) -> Result<(T, Option<usize>)> {
	let Some(reader) = reader else {
		return Ok((write(Output { file, notify: None })?, None));
	};
	let (tx, rx) = channel();
	std::thread::scope(|scope| {
		let worker = scope.spawn(move || {
			port_14155::check_stream(Input {
				file: reader,
				ready: rx,
				available: 0,
			})
		});
		let result = write(Output { file, notify: Some(tx) });
		let checked = worker.join();
		let value = result?;
		ensure!(checked.is_ok(), "readback verification worker panicked");
		Ok((value, Some(checked.unwrap()?)))
	})
}
