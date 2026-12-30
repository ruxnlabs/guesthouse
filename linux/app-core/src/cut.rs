//! The places where a change to a disk can be cut short: by a crash, a power cut or a kill. The code that
//! changes one calls [`point`] between any two steps, which does nothing in a program. A test has it end
//! the change there, as a kill does: nothing the change would still have cleaned up is.

#[cfg(not(test))]
pub(crate) fn point() {}

/// A boundary before an operation that can fail, including a sync after rename.
pub(crate) fn io() -> std::io::Result<()> {
    point();
    #[cfg(test)]
    stand_in::fail_if_due()?;
    Ok(())
}

#[cfg(test)]
pub(crate) use stand_in::{interrupt_after, point, run_cut_at, run_met_at};

#[cfg(test)]
mod stand_in {
    use std::cell::{Cell, RefCell};
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

    struct Cut;

    /// How many points are still passed before it, and what it does.
    type Met = (usize, Box<dyn FnOnce()>);

    thread_local! {
        static KILL: Cell<bool> = const { Cell::new(false) };
        static ERROR: Cell<Option<(usize, i32)>> = const { Cell::new(None) };
        /// How many points are still passed. None passes them all.
        static LEFT: Cell<Option<usize>> = const { Cell::new(None) };
        /// What somebody else does at one of them.
        static MET: RefCell<Option<Met>> = const { RefCell::new(None) };
    }

    /// Called only in the short-lived process that owns the test change.
    pub(crate) fn interrupt_after(count: usize, errno: i32) {
        if errno == 0 {
            KILL.set(true);
            LEFT.set(Some(count));
        } else {
            ERROR.set(Some((count, errno)));
        }
    }

    pub(super) fn fail_if_due() -> std::io::Result<()> {
        if let Some((left, errno)) = ERROR.take() {
            if left == 0 {
                return Err(std::io::Error::from_raw_os_error(errno));
            }
            ERROR.set(Some((left - 1, errno)));
        }
        Ok(())
    }

    pub(crate) fn point() {
        match MET.take() {
            Some((0, meanwhile)) => meanwhile(),
            met => MET.set(met.map(|(left, meanwhile)| (left - 1, meanwhile))),
        }
        match LEFT.get() {
            Some(0) if KILL.get() => {
                use rustix::process::{Signal, getpid, kill_process};
                kill_process(getpid(), Signal::KILL).unwrap();
                unreachable!()
            }
            Some(0) => resume_unwind(Box::new(Cut)),
            left => LEFT.set(left.map(|left| left - 1)),
        }
    }

    /// Runs `change`, and `meanwhile` when it has passed `points` of them. Says whether it came that far too.
    pub(crate) fn run_met_at<T>(
        points: usize,
        meanwhile: impl FnOnce() + 'static,
        change: impl FnOnce() -> T,
    ) -> (T, bool) {
        MET.set(Some((points, Box::new(meanwhile))));
        let done = change();
        (done, MET.take().is_none())
    }

    /// Runs `change` until it has passed `points` of them, and says what it returned, or nothing if it
    /// was cut short there. Locks go with it, as they do with a process.
    pub(crate) fn run_cut_at<T>(points: usize, change: impl FnOnce() -> T) -> Option<T> {
        LEFT.set(Some(points));
        let done = catch_unwind(AssertUnwindSafe(change));
        LEFT.set(None);
        done.map_err(|why| {
            if !why.is::<Cut>() {
                resume_unwind(why)
            }
        })
        .ok()
    }
}
