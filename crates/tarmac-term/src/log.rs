use std::collections::VecDeque;

use crate::Error;

/// Unacknowledged output after which a subscriber is paused (spec section 2.6).
pub const SUBSCRIBER_BYTES: usize = 2 * 1024 * 1024;

/// Output the log keeps for subscribers that are behind, the old `replayCompactBytes`: a paused
/// subscriber may fall this far behind before it has to resync.
pub const RETAIN_BYTES: usize = 8 * 1024 * 1024;

/// Retention cost of a record besides its bytes, so that many tiny records stay bounded too.
const RECORD_OVERHEAD: usize = 64;

/// One numbered record: a PTY output block or a size change (spec section 2.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    Output(Vec<u8>),
    Resize { cols: u16, rows: u16 },
}

impl Record {
    /// Bytes counted against [`SUBSCRIBER_BYTES`].
    pub fn output_bytes(&self) -> usize {
        match self {
            Record::Output(data) => data.len(),
            Record::Resize { .. } => 0,
        }
    }
}

/// Records of one session, numbered from 1 in arrival order, keeping the recent ones.
#[derive(Debug)]
pub struct OutputLog {
    records: VecDeque<Record>,
    /// Sequence number of `records[0]`.
    first: u64,
    retained: usize,
    retain: usize,
}

impl Default for OutputLog {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputLog {
    pub fn new() -> Self {
        Self::with_retention(RETAIN_BYTES)
    }

    /// Keep about `bytes` of recent records (always at least the newest one).
    pub fn with_retention(bytes: usize) -> Self {
        Self {
            records: VecDeque::new(),
            first: 1,
            retained: 0,
            retain: bytes,
        }
    }

    /// Sequence number of the newest record, 0 before the first one. A snapshot taken now has
    /// this `seq`.
    pub fn last_seq(&self) -> u64 {
        self.first + self.records.len() as u64 - 1
    }

    /// Oldest retained sequence number (`last_seq() + 1` when nothing is retained).
    pub fn first_seq(&self) -> u64 {
        self.first
    }

    pub fn push_output(&mut self, data: Vec<u8>) -> u64 {
        self.push(Record::Output(data))
    }

    pub fn push_resize(&mut self, cols: u16, rows: u16) -> u64 {
        self.push(Record::Resize { cols, rows })
    }

    pub fn get(&self, seq: u64) -> Option<&Record> {
        let index = usize::try_from(seq.checked_sub(self.first)?).ok()?;
        self.records.get(index)
    }

    fn push(&mut self, record: Record) -> u64 {
        self.retained += cost(&record);
        self.records.push_back(record);
        while self.retained > self.retain && self.records.len() > 1 {
            if let Some(old) = self.records.pop_front() {
                self.retained -= cost(&old);
                self.first += 1;
            }
        }
        self.last_seq()
    }
}

fn cost(record: &Record) -> usize {
    record.output_bytes() + RECORD_OVERHEAD
}

/// Flow control of one attached connection: what was sent and what it acknowledged.
#[derive(Debug)]
pub struct Subscriber {
    sent: u64,
    acked: u64,
    /// Sent, unacknowledged records with their output bytes.
    in_flight: VecDeque<(u64, usize)>,
    unacked: usize,
}

impl Subscriber {
    /// A subscriber that received a snapshot with this `seq`.
    pub fn new(snapshot_seq: u64) -> Self {
        Self {
            sent: snapshot_seq,
            acked: snapshot_seq,
            in_flight: VecDeque::new(),
            unacked: 0,
        }
    }

    pub fn sent(&self) -> u64 {
        self.sent
    }

    pub fn acked(&self) -> u64 {
        self.acked
    }

    pub fn unacked_bytes(&self) -> usize {
        self.unacked
    }

    /// No more output is sent until an acknowledgement arrives.
    pub fn is_paused(&self) -> bool {
        self.unacked >= SUBSCRIBER_BYTES
    }

    /// Records to send next, in order, until the subscriber is paused or has everything.
    /// [`Error::Behind`] means the log no longer holds the next record: send `resync`.
    pub fn pull<'a>(&mut self, log: &'a OutputLog) -> Result<Vec<(u64, &'a Record)>, Error> {
        if self.sent < log.last_seq() && self.sent + 1 < log.first_seq() {
            return Err(Error::Behind);
        }
        let mut records = Vec::new();
        while !self.is_paused() {
            let Some(record) = log.get(self.sent + 1) else {
                break;
            };
            self.sent += 1;
            let bytes = record.output_bytes();
            self.unacked += bytes;
            self.in_flight.push_back((self.sent, bytes));
            records.push((self.sent, record));
        }
        Ok(records)
    }

    /// Acknowledge every record up to `seq`; it must lie between the last acknowledgement and
    /// the last record sent.
    pub fn ack(&mut self, seq: u64) -> Result<(), Error> {
        if seq < self.acked || seq > self.sent {
            return Err(Error::InvalidAck);
        }
        self.acked = seq;
        while let Some(&(sent, bytes)) = self.in_flight.front() {
            if sent > seq {
                break;
            }
            self.unacked -= bytes;
            self.in_flight.pop_front();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seqs(records: &[(u64, &Record)]) -> Vec<u64> {
        records.iter().map(|(seq, _)| *seq).collect()
    }

    // replay.test.ts: replay log keeps resize ordered and refuses cursors before the base.
    // Records are no longer merged: the client applies each one as it was cut.
    #[test]
    fn output_and_resize_share_one_sequence_starting_at_one() {
        let mut log = OutputLog::new();
        assert_eq!(log.last_seq(), 0);
        assert_eq!(log.push_output(b"ab".to_vec()), 1);
        assert_eq!(log.push_output(b"cd".to_vec()), 2);
        assert_eq!(log.push_resize(90, 30), 3);
        assert_eq!(log.push_output(b"ef".to_vec()), 4);
        assert_eq!(log.get(0), None);
        assert_eq!(log.get(3), Some(&Record::Resize { cols: 90, rows: 30 }));
        assert_eq!(log.get(5), None);
        let mut sub = Subscriber::new(0);
        let records = sub.pull(&log).unwrap();
        assert_eq!(seqs(&records), [1, 2, 3, 4]);
        assert_eq!(records[1].1, &Record::Output(b"cd".to_vec()));
        assert_eq!(
            sub.unacked_bytes(),
            6,
            "resize records carry no output bytes"
        );
        assert!(sub.pull(&log).unwrap().is_empty());
        let mut late = Subscriber::new(4);
        assert!(late.pull(&log).unwrap().is_empty());
    }

    #[test]
    fn trimmed_records_make_a_subscriber_behind_but_not_a_newer_one() {
        let mut log = OutputLog::with_retention(3 * (1000 + RECORD_OVERHEAD));
        for _ in 0..10 {
            log.push_output(vec![b'x'; 1000]);
        }
        assert_eq!((log.first_seq(), log.last_seq()), (8, 10));
        assert!(matches!(Subscriber::new(6).pull(&log), Err(Error::Behind)));
        assert_eq!(seqs(&Subscriber::new(7).pull(&log).unwrap()), [8, 9, 10]);
        // A subscriber that already has everything is never behind.
        assert!(Subscriber::new(10).pull(&log).unwrap().is_empty());
        // The newest record stays even when it alone exceeds the retention.
        log.push_output(vec![b'y'; 10_000]);
        assert_eq!((log.first_seq(), log.last_seq()), (11, 11));
    }

    #[test]
    fn many_tiny_records_are_bounded_by_their_overhead() {
        let mut log = OutputLog::with_retention(64 * 1024);
        for _ in 0..100_000 {
            log.push_output(vec![b'x']);
        }
        assert!(log.records.len() <= 64 * 1024 / RECORD_OVERHEAD);
    }

    // replay.test.ts: a read stops at its total budget so a subscriber far behind is paced.
    // snapshot-parts.test.ts: a subscriber far behind receives its backlog paced by
    // acknowledgements.
    #[test]
    fn unacknowledged_output_pauses_at_two_mib_and_acks_resume_it() {
        let mut log = OutputLog::new();
        for _ in 0..100 {
            log.push_output(vec![b'x'; 64 * 1024]);
        }
        let mut sub = Subscriber::new(0);
        let first = sub.pull(&log).unwrap();
        assert_eq!(first.len(), SUBSCRIBER_BYTES / (64 * 1024));
        assert!(sub.is_paused());
        assert!(
            sub.pull(&log).unwrap().is_empty(),
            "paused until acknowledged"
        );
        sub.ack(3).unwrap();
        assert_eq!(seqs(&sub.pull(&log).unwrap()), [33, 34, 35]);
        let mut received = 35;
        while received < 100 {
            sub.ack(sub.sent()).unwrap();
            let records = sub.pull(&log).unwrap();
            assert!(!records.is_empty());
            assert!(sub.unacked_bytes() <= SUBSCRIBER_BYTES);
            received = records.last().unwrap().0;
        }
        assert_eq!(sub.sent(), 100);
        // A single record larger than the budget is still sent, then pauses.
        log.push_output(vec![b'y'; SUBSCRIBER_BYTES + 1]);
        sub.ack(100).unwrap();
        assert_eq!(seqs(&sub.pull(&log).unwrap()), [101]);
        assert!(sub.is_paused());
    }

    // snapshot-parts.test.ts: acknowledgements outside the sent range are rejected.
    #[test]
    fn acknowledgements_must_lie_between_the_last_ack_and_the_last_record_sent() {
        let mut log = OutputLog::new();
        log.push_output(b"a".to_vec());
        log.push_output(b"b".to_vec());
        let mut sub = Subscriber::new(0);
        assert!(
            matches!(sub.ack(1), Err(Error::InvalidAck)),
            "nothing sent yet"
        );
        sub.pull(&log).unwrap();
        sub.ack(1).unwrap();
        assert!(
            matches!(sub.ack(0), Err(Error::InvalidAck)),
            "acknowledgements never go back"
        );
        assert!(matches!(sub.ack(3), Err(Error::InvalidAck)));
        sub.ack(1).unwrap();
        sub.ack(2).unwrap();
        assert_eq!((sub.acked(), sub.unacked_bytes()), (2, 0));
    }
}
