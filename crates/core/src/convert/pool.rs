use rayon::prelude::*;

/// One bounded pool per pipeline stage. A serial stage runs entirely on its caller.
pub(crate) struct WorkerPool(Option<rayon::ThreadPool>);

impl WorkerPool {
	pub(crate) fn new(threads: usize) -> anyhow::Result<Self> {
		let pool = (threads > 1)
			.then(|| rayon::ThreadPoolBuilder::new().num_threads(threads).build())
			.transpose()?;
		Ok(Self(pool))
	}

	/// Indexed collection preserves input order even when workers steal uneven jobs.
	pub(crate) fn map<T: Send, R: Send>(&self, items: Vec<T>, f: impl Fn(T) -> R + Send + Sync) -> Vec<R> {
		match &self.0 {
			Some(pool) if items.len() > 1 => pool.install(|| items.into_par_iter().map(f).collect()),
			_ => items.into_iter().map(f).collect(),
		}
	}
}
