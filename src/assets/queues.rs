use std::{array, collections::VecDeque};

/// Decides which work goes first, defining a strict relative order at every
/// queued stage, no latency promise, and never bypasses the frame budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[non_exhaustive]
pub enum Priority {
    High,
    #[default]
    Normal,
    Low,
}

impl Priority {
    const PRIORITY_COUNT: usize = 3;

    pub const fn index(self) -> usize {
        self as usize
    }
}

pub(super) struct JobQueues<J> {
    io: [VecDeque<J>; Priority::PRIORITY_COUNT],
    parse: [VecDeque<J>; Priority::PRIORITY_COUNT],
}

impl<J> JobQueues<J> {
    pub(super) fn new() -> Self {
        Self {
            io: array::from_fn(|_| VecDeque::new()),
            parse: array::from_fn(|_| VecDeque::new()),
        }
    }

    pub(super) fn pop_io(&mut self) -> Option<J> {
        for v in &mut self.io {
            if let Some(j) = v.pop_front() {
                return Some(j);
            }
        }

        None
    }

    pub(super) fn pop_parse(&mut self) -> Option<J> {
        for v in &mut self.parse {
            if let Some(j) = v.pop_front() {
                return Some(j);
            }
        }

        None
    }

    pub(super) fn push_io(&mut self, p: Priority, job: J) {
        self.io[p.index()].push_back(job)
    }

    pub(super) fn push_parse(&mut self, p: Priority, job: J) {
        self.parse[p.index()].push_back(job)
    }
}

#[cfg(test)]
mod tests {
    use std::iter;

    use super::*;

    const ALL: [Priority; Priority::PRIORITY_COUNT] =
        [Priority::High, Priority::Normal, Priority::Low];

    fn drain_io<J>(queues: &mut JobQueues<J>) -> Vec<J> {
        iter::from_fn(|| queues.pop_io()).collect()
    }

    fn drain_parse<J>(queues: &mut JobQueues<J>) -> Vec<J> {
        iter::from_fn(|| queues.pop_parse()).collect()
    }

    #[test]
    fn priority_indices_are_dense_and_ordered() {
        assert_eq!(ALL.map(Priority::index), [0, 1, 2]);
    }

    #[test]
    fn priority_defaults_to_normal() {
        assert_eq!(Priority::default(), Priority::Normal);
    }

    #[test]
    fn new_queues_are_empty() {
        let mut queues = JobQueues::<u32>::new();
        assert_eq!(queues.pop_io(), None);
        assert_eq!(queues.pop_parse(), None);
    }

    #[test]
    fn io_pops_by_priority_then_fifo() {
        let mut queues = JobQueues::new();
        for round in 0..2 {
            for p in [Priority::Low, Priority::High, Priority::Normal] {
                queues.push_io(p, (p, round));
            }
        }

        assert_eq!(
            drain_io(&mut queues),
            [
                (Priority::High, 0),
                (Priority::High, 1),
                (Priority::Normal, 0),
                (Priority::Normal, 1),
                (Priority::Low, 0),
                (Priority::Low, 1),
            ]
        );
    }

    #[test]
    fn parse_pops_by_priority_then_fifo() {
        let mut queues = JobQueues::new();
        for round in 0..2 {
            for p in [Priority::Low, Priority::High, Priority::Normal] {
                queues.push_parse(p, (p, round));
            }
        }

        assert_eq!(
            drain_parse(&mut queues),
            [
                (Priority::High, 0),
                (Priority::High, 1),
                (Priority::Normal, 0),
                (Priority::Normal, 1),
                (Priority::Low, 0),
                (Priority::Low, 1),
            ]
        );
    }

    #[test]
    fn late_high_priority_job_overtakes_waiting_jobs() {
        let mut queues = JobQueues::new();
        queues.push_io(Priority::Low, "low");
        queues.push_io(Priority::Normal, "normal 1");
        queues.push_io(Priority::Normal, "normal 2");
        assert_eq!(queues.pop_io(), Some("normal 1"));

        queues.push_io(Priority::High, "high");
        assert_eq!(drain_io(&mut queues), ["high", "normal 2", "low"]);
    }

    #[test]
    fn stages_are_independent() {
        let mut queues = JobQueues::new();
        queues.push_io(Priority::Low, "io");
        queues.push_parse(Priority::High, "parse");

        assert_eq!(drain_io(&mut queues), ["io"]);
        assert_eq!(drain_parse(&mut queues), ["parse"]);
    }

    #[test]
    fn drained_queues_can_be_reused() {
        let mut queues = JobQueues::new();
        queues.push_io(Priority::Normal, 1);
        assert_eq!(drain_io(&mut queues), [1]);

        queues.push_io(Priority::Normal, 2);
        assert_eq!(drain_io(&mut queues), [2]);
    }
}
