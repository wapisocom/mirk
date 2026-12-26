//! Reading transcripts beside the person's work.
//!
//! A computer notices when gigabytes are read in one go: the disk, the memory and the virus scanner
//! are busy with nothing else. What nobody waits for is therefore read with pauses, and can be broken
//! off at any point.

use std::cell::RefCell;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Says whether the reading has to end, because Mirk quits or something more urgent begins.
pub type Stop = Arc<dyn Fn() -> bool + Send + Sync>;

/// A pause is this many times as long as the work before it, so at most a quarter of the time is
/// spent on reading.
const PAUSE: u32 = 3;
/// Less work than this goes on without a pause.
const WORK: Duration = Duration::from_millis(20);
/// The work can seem long because the computer slept meanwhile.
const LONGEST_PAUSE: Duration = Duration::from_secs(30);
/// How soon a pause notices that it has to end.
const STEP: Duration = Duration::from_millis(50);

struct Pace {
    stop: Stop,
    with_pauses: bool,
    working_since: Instant,
    paused: Duration,
}

thread_local! {
    static PACE: RefCell<Option<Pace>> = const { RefCell::new(None) };
}

/// Does `work` on this thread. The transcripts that it reads take pauses if `with_pauses` is set,
/// and give an error once `stop` says so.
pub fn run<T>(with_pauses: bool, stop: Stop, work: impl FnOnce() -> T) -> T {
    struct Reset(Option<Pace>);
    impl Drop for Reset {
        fn drop(&mut self) {
            PACE.set(self.0.take());
        }
    }
    let before = PACE.replace(Some(Pace {
        stop,
        with_pauses,
        working_since: Instant::now(),
        paused: Duration::ZERO,
    }));
    let _reset = Reset(before);
    work()
}

/// Does `work` as this thread did before, but its reading also ends when `stop` says so.
pub fn also_stopped_by<T>(stop: Stop, work: impl FnOnce() -> T) -> T {
    struct Reset(Stop);
    impl Drop for Reset {
        fn drop(&mut self) {
            let before = Arc::clone(&self.0);
            PACE.with_borrow_mut(|pace| {
                if let Some(pace) = pace {
                    pace.stop = before;
                }
            });
        }
    }
    let before = PACE.with_borrow_mut(|pace| {
        let pace = pace.as_mut()?;
        let (before, more) = (Arc::clone(&pace.stop), Arc::clone(&stop));
        let reset = Reset(Arc::clone(&before));
        pace.stop = Arc::new(move || before() || more());
        Some(reset)
    });
    match before {
        Some(_reset) => work(),
        None => run(false, stop, work),
    }
}

/// Whether the work of this thread has to end.
pub fn is_stopped() -> bool {
    PACE.with_borrow(|pace| pace.as_ref().is_some_and(|pace| (pace.stop)()))
}

/// Pauses for the work since the last pause.
pub fn pause() {
    PACE.with_borrow_mut(|pace| {
        let Some(pace) = pace.as_mut().filter(|pace| pace.with_pauses) else {
            return;
        };
        let worked = pace.working_since.elapsed();
        if worked < WORK {
            return;
        }
        let begin = Instant::now();
        let length = (worked * PAUSE).min(LONGEST_PAUSE);
        while begin.elapsed() < length && !(pace.stop)() {
            std::thread::sleep(STEP.min(length));
        }
        pace.paused += begin.elapsed();
        pace.working_since = Instant::now();
    });
}

/// How long `work` takes without its pauses.
pub fn timed<T>(work: impl FnOnce() -> T) -> (T, Duration) {
    let paused = || PACE.with_borrow(|pace| pace.as_ref().map_or(Duration::ZERO, |p| p.paused));
    let (begin, before) = (Instant::now(), paused());
    let done = work();
    let pauses = paused().saturating_sub(before);
    (done, begin.elapsed().saturating_sub(pauses))
}

/// A file that is read at the pace of this thread.
pub(crate) struct Gentle<R>(R);

pub(crate) fn open(path: &Path) -> io::Result<Gentle<File>> {
    Ok(Gentle(File::open(path)?))
}

impl Gentle<File> {
    pub(crate) fn len(&self) -> io::Result<u64> {
        Ok(self.0.metadata()?.len())
    }

    /// Leaves out all but so many bytes at the end. `false`: the file has no more than that.
    pub(crate) fn skip_to_end(&mut self, length: u64) -> io::Result<bool> {
        let start = self.len()?.saturating_sub(length);
        self.0.seek(SeekFrom::Start(start))?;
        Ok(start > 0)
    }
}

impl<R: Seek> Seek for Gentle<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.0.seek(to)
    }
}

impl<R: Read> Read for Gentle<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Also for the time in which the last part was used.
        pause();
        if is_stopped() {
            return Err(io::Error::other("the reading was broken off"));
        }
        self.0.read(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Gives one byte at a time, and takes a while for it.
    struct Slow(usize);

    impl Read for Slow {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0 == 0 {
                return Ok(0);
            }
            self.0 -= 1;
            std::thread::sleep(Duration::from_millis(30));
            buf[0] = b'x';
            Ok(1)
        }
    }

    fn read(bytes: usize) -> io::Result<usize> {
        Gentle(Slow(bytes)).read_to_end(&mut Vec::new())
    }

    #[test]
    fn reading_takes_a_quarter_of_the_time() {
        let begin = Instant::now();
        let (done, worked) = timed(|| run(true, Arc::new(|| false), || timed(|| read(4))));
        let whole = begin.elapsed();
        assert_eq!(done.0.unwrap(), 4);
        assert!(done.1 >= Duration::from_millis(120));
        assert!(whole >= done.1 * 3, "{whole:?} for {:?}", done.1);
        assert!(worked >= done.1);
        // Nothing is left of it afterwards.
        assert!(!is_stopped());
        let (_, worked) = timed(|| read(4));
        assert!(worked >= Duration::from_millis(120));
    }

    #[test]
    fn work_inside_of_other_work_can_have_an_end_of_its_own() {
        let ends = || also_stopped_by(Arc::new(|| true), || (read(1).is_err(), is_stopped()));
        assert_eq!(ends(), (true, true));
        run(false, Arc::new(|| false), || {
            assert_eq!(ends(), (true, true));
            assert!(!is_stopped());
            assert_eq!(read(1).unwrap(), 1);
        });
        run(false, Arc::new(|| true), || {
            assert!(also_stopped_by(Arc::new(|| false), is_stopped));
        });
    }

    #[test]
    fn a_pause_ends_when_the_reading_has_to() {
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        let stop = Arc::new(move || counter.fetch_add(1, Ordering::Relaxed) > 4);
        let broken = run(true, stop, || {
            let read = read(1000);
            assert!(is_stopped());
            read
        });
        assert!(broken.is_err());
        assert!(asked.load(Ordering::Relaxed) < 20);
    }
}
