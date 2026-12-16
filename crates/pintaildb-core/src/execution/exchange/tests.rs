use super::*;
use crate::execution::execute_plan_with;
use crate::execution::physical::{PhysicalChunkScan, PhysicalOperator, SharedSourceState, SourceState};
use parking_lot::Mutex;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::DataChunk;
use pintaildb_common::{Error, ErrorKind};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const ID: ExchangeId = ExchangeId { query: 1, exchange: 0 };

/// A chunk of one BIGINT column with `values`.
fn chunk(values: impl IntoIterator<Item = i64>) -> DataChunk {
    let values: Vec<i64> = values.into_iter().collect();
    let mut chunk = DataChunk::with_capacity(&[LogicalType::BIGINT], values.len().max(1));
    for value in values {
        chunk.append_row(&[Value::bigint(value)]).unwrap();
    }
    chunk
}

fn values(chunk: &DataChunk) -> Vec<i64> {
    (0..chunk.len())
        .map(|row| match chunk.get_value(0, row).data() {
            ValueData::Int64(value) => *value,
            other => panic!("not a BIGINT: {other:?}"),
        })
        .collect()
}

fn spec(partitions: usize, producers: usize, byte_cap: usize) -> ExchangeSpec {
    ExchangeSpec {
        partitions,
        producers,
        byte_cap,
    }
}

#[test]
fn frames_are_read_by_sequence_and_freed_when_acknowledged() {
    let transport = InMemoryTransport::new();
    transport.open(ID, spec(2, 1, DEFAULT_BYTE_CAP)).unwrap();
    assert!(matches!(transport.fetch(ID, 0, 0).unwrap(), Fetch::NotReady));
    assert!(transport.push(ID, 0, chunk([1, 2])).unwrap());
    assert!(transport.push(ID, 0, chunk([3])).unwrap());
    assert!(transport.push(ID, 1, chunk([4])).unwrap());
    // a frame can be read again until it is acknowledged
    for _ in 0..2 {
        let Fetch::Frame(frame) = transport.fetch(ID, 0, 0).unwrap() else {
            panic!("frame 0")
        };
        assert_eq!(values(&frame), [1, 2]);
    }
    transport.acknowledge(ID, 0, 0).unwrap();
    assert!(transport.fetch(ID, 0, 0).is_err(), "frame 0 is gone");
    let Fetch::Frame(frame) = transport.fetch(ID, 0, 1).unwrap() else {
        panic!("frame 1")
    };
    assert_eq!(values(&frame), [3]);
    // the producers aren't done: what comes after the last frame is not there yet
    assert!(matches!(transport.fetch(ID, 0, 2).unwrap(), Fetch::NotReady));
    transport.producer_done(ID).unwrap();
    assert!(matches!(transport.fetch(ID, 0, 2).unwrap(), Fetch::Finished));
    assert!(transport.acknowledge(ID, 0, 5).is_err(), "frame 5 was never there");
    let statistics = transport.statistics(ID).unwrap();
    assert_eq!(
        statistics[0],
        PartitionStatistics {
            frames: 2,
            rows: 3,
            bytes: 24
        }
    );
    assert_eq!(
        statistics[1],
        PartitionStatistics {
            frames: 1,
            rows: 1,
            bytes: 8
        }
    );
    transport.close(ID);
    assert!(transport.fetch(ID, 0, 1).is_err());
}

#[test]
fn producers_pause_past_the_cap_until_frames_are_acknowledged() {
    let transport = InMemoryTransport::new();
    transport.open(ID, spec(1, 1, 16)).unwrap();
    assert!(transport.push(ID, 0, chunk([1])).unwrap());
    assert!(!transport.push(ID, 0, chunk([2])).unwrap(), "16 bytes held: pause");
    assert!(!transport.wait_writable(ID, Duration::from_millis(1)));
    let Fetch::Frame(_) = transport.fetch(ID, 0, 0).unwrap() else {
        panic!("frame 0")
    };
    transport.acknowledge(ID, 0, 0).unwrap();
    assert!(transport.wait_writable(ID, Duration::from_millis(1)));
}

#[test]
fn a_failure_wakes_both_sides_and_keeps_its_first_message() {
    let transport = InMemoryTransport::new();
    transport.open(ID, spec(1, 1, 8)).unwrap();
    transport.push(ID, 0, chunk([1])).unwrap();
    transport.fail(ID, "disk full");
    transport.fail(ID, "Exchange failed: disk full");
    assert!(transport.wait_writable(ID, Duration::from_secs(10)));
    assert!(transport.wait_readable(ID, 0, 5, Duration::from_secs(10)));
    let error = transport.fetch(ID, 0, 0).unwrap_err();
    assert_eq!(error.message, "Exchange failed: disk full");
    assert!(transport.push(ID, 0, chunk([2])).is_err());
}

#[test]
fn opening_twice_or_without_partitions_fails() {
    let transport = InMemoryTransport::new();
    assert!(transport.open(ID, spec(0, 1, 8)).is_err());
    transport.open(ID, spec(1, 1, 8)).unwrap();
    assert!(transport.open(ID, spec(1, 1, 8)).is_err());
}

/// A source whose morsels are `chunks`, which threads read at once.
#[derive(Debug)]
struct Morsels {
    types: Vec<LogicalType>,
    chunks: Arc<Vec<DataChunk>>,
}

impl PhysicalOperator for Morsels {
    fn name(&self) -> &'static str {
        "MORSELS"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(0usize)
    }
    fn get_data(&self, state: &mut SourceState) -> pintaildb_common::Result<Option<DataChunk>> {
        let next = state.downcast_mut::<usize>().unwrap();
        *next += 1;
        Ok(self.chunks.get(*next - 1).cloned())
    }
    fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        Some((Box::new(()), self.chunks.len()))
    }
    fn parallel_chunk(&self, _state: &SharedSourceState, index: usize) -> pintaildb_common::Result<Option<DataChunk>> {
        Ok(self.chunks.get(index).cloned())
    }
}

/// A sink that keeps the BIGINT values it gets, and can fail after some chunks.
#[derive(Debug)]
struct Collect {
    types: Vec<LogicalType>,
    children: Vec<Box<dyn PhysicalOperator>>,
    values: Mutex<Vec<i64>>,
    fail_after: Option<usize>,
    chunks: AtomicUsize,
}

impl Collect {
    fn new(child: Box<dyn PhysicalOperator>, fail_after: Option<usize>) -> Self {
        Self {
            types: child.types().to_vec(),
            children: vec![child],
            values: Mutex::new(Vec::new()),
            fail_after,
            chunks: AtomicUsize::new(0),
        }
    }
}

impl PhysicalOperator for Collect {
    fn name(&self) -> &'static str {
        "COLLECT"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.children
    }
    fn is_sink(&self) -> bool {
        true
    }
    fn sink(&self, chunk: &DataChunk) -> pintaildb_common::Result<()> {
        if self
            .fail_after
            .is_some_and(|after| self.chunks.fetch_add(1, Ordering::Relaxed) >= after)
        {
            return Err(Error::new(ErrorKind::Executor, "the consumer broke"));
        }
        self.values.lock().extend(values(chunk));
        Ok(())
    }
}

/// `count` values in chunks of `per_chunk`.
fn input(count: i64, per_chunk: i64) -> Vec<DataChunk> {
    (0..count)
        .step_by(per_chunk as usize)
        .map(|start| chunk(start..(start + per_chunk).min(count)))
        .collect()
}

/// Runs a producer fragment (`source` into an exchange sink with `partitioning`) and one consumer fragment per
/// partition, at once; returns the values each consumer got, or the error.
fn run_exchange(
    source: Box<dyn PhysicalOperator>,
    partitioning: Partitioning,
    partitions: usize,
    byte_cap: usize,
    threads: usize,
    consumer_fails_after: Option<usize>,
) -> pintaildb_common::Result<Vec<Vec<i64>>> {
    let transport: Arc<dyn ExchangeTransport> = Arc::new(InMemoryTransport::new());
    transport.open(ID, spec(partitions, 1, byte_cap))?;
    let sink = PhysicalExchangeSink::new(source, Arc::clone(&transport), ID, partitioning, partitions);
    let consumers: Vec<Collect> = (0..partitions)
        .map(|partition| {
            let source = PhysicalExchangeSource {
                types: vec![LogicalType::BIGINT],
                transport: Arc::clone(&transport),
                id: ID,
                partition,
            };
            Collect::new(Box::new(source), consumer_fails_after.filter(|_| partition == 0))
        })
        .collect();
    let mut fragments: Vec<Fragment<'_>> = vec![Box::new(|| execute_plan_with(&sink, threads))];
    for consumer in &consumers {
        fragments.push(Box::new(move || execute_plan_with(consumer, 1)));
    }
    run_fragments(transport.as_ref(), &[ID], fragments)?;
    let statistics = transport.statistics(ID)?;
    for (consumer, partition) in consumers.iter().zip(&statistics) {
        assert_eq!(
            consumer.values.lock().len() as u64,
            partition.rows,
            "statistics count the rows read"
        );
    }
    transport.close(ID);
    Ok(consumers.into_iter().map(|c| c.values.into_inner()).collect())
}

fn sorted(mut values: Vec<i64>) -> Vec<i64> {
    values.sort_unstable();
    values
}

/// Every value reached exactly one partition, and equal values the same one.
fn check_hash_partitions(partitions: &[Vec<i64>], count: i64) {
    let mut seen = BTreeMap::new();
    for (partition, values) in partitions.iter().enumerate() {
        for &value in values {
            assert!(
                seen.insert(value, partition).is_none(),
                "{value} reached two partitions"
            );
        }
    }
    assert_eq!(seen.keys().copied().collect::<Vec<_>>(), (0..count).collect::<Vec<_>>());
    assert!(partitions.iter().all(|p| !p.is_empty()), "every partition gets rows");
}

#[test]
fn a_serial_producer_hashes_rows_into_partitions_through_a_small_buffer() {
    let source = PhysicalChunkScan {
        types: vec![LogicalType::BIGINT],
        chunks: Arc::new(input(20_000, 100)),
    };
    // a cap of two chunks: the producer waits on the consumers again and again
    let partitions = run_exchange(Box::new(source), Partitioning::Hash(vec![0]), 3, 1_600, 1, None).unwrap();
    check_hash_partitions(&partitions, 20_000);
}

#[test]
fn parallel_producers_pause_at_morsel_ends_and_resume() {
    let source = Morsels {
        types: vec![LogicalType::BIGINT],
        chunks: Arc::new(input(50_000, 250)),
    };
    let partitions = run_exchange(Box::new(source), Partitioning::Hash(vec![0]), 4, 2_000, 4, None).unwrap();
    check_hash_partitions(&partitions, 50_000);
}

#[test]
fn hash_partitions_depend_on_the_value_only() {
    let first = run_exchange(
        Box::new(PhysicalChunkScan {
            types: vec![LogicalType::BIGINT],
            chunks: Arc::new(input(1_000, 7)),
        }),
        Partitioning::Hash(vec![0]),
        3,
        DEFAULT_BYTE_CAP,
        1,
        None,
    )
    .unwrap();
    let second = run_exchange(
        Box::new(Morsels {
            types: vec![LogicalType::BIGINT],
            chunks: Arc::new(input(1_000, 13)),
        }),
        Partitioning::Hash(vec![0]),
        3,
        DEFAULT_BYTE_CAP,
        4,
        None,
    )
    .unwrap();
    let first: Vec<Vec<i64>> = first.into_iter().map(sorted).collect();
    let second: Vec<Vec<i64>> = second.into_iter().map(sorted).collect();
    assert_eq!(first, second);
}

#[test]
fn broadcast_and_gather() {
    let scan = |chunks| {
        Box::new(PhysicalChunkScan {
            types: vec![LogicalType::BIGINT],
            chunks: Arc::new(chunks),
        })
    };
    let broadcast = run_exchange(scan(input(500, 50)), Partitioning::Broadcast, 3, 800, 1, None).unwrap();
    for partition in broadcast {
        assert_eq!(partition, (0..500).collect::<Vec<_>>(), "in order, all of them");
    }
    let gather = run_exchange(scan(input(500, 50)), Partitioning::Gather, 1, 800, 1, None).unwrap();
    assert_eq!(gather, vec![(0..500).collect::<Vec<_>>()]);
}

#[test]
fn a_failing_consumer_stops_the_producer() {
    let source = Morsels {
        types: vec![LogicalType::BIGINT],
        chunks: Arc::new(input(100_000, 100)),
    };
    // the consumer of partition 0 fails at once; with a small cap the producer would otherwise wait for ever
    let error = run_exchange(Box::new(source), Partitioning::Hash(vec![0]), 2, 800, 4, Some(0)).unwrap_err();
    assert_eq!(error.message, "the consumer broke");
}

#[test]
fn a_failing_producer_stops_the_consumers() {
    #[derive(Debug)]
    struct Broken(Vec<LogicalType>);
    impl PhysicalOperator for Broken {
        fn name(&self) -> &'static str {
            "BROKEN"
        }
        fn types(&self) -> &[LogicalType] {
            &self.0
        }
        fn is_source(&self) -> bool {
            true
        }
        fn get_data(&self, _state: &mut SourceState) -> pintaildb_common::Result<Option<DataChunk>> {
            Err(Error::new(ErrorKind::Io, "the file went away"))
        }
    }
    let error = run_exchange(
        Box::new(Broken(vec![LogicalType::BIGINT])),
        Partitioning::Gather,
        1,
        800,
        1,
        None,
    )
    .unwrap_err();
    assert_eq!(error.message, "the file went away");
}

#[test]
fn chunk_bytes_counts_fixed_width_per_row() {
    assert_eq!(chunk_bytes(&chunk(0..10)), 80);
}
