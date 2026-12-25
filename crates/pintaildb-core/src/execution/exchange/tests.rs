use super::*;
use crate::execution::arrivals::{Arrival, ArrivingSource};
use crate::execution::execute_plan_with;
use crate::execution::physical::{LocalSinkState, PhysicalChunkScan, PhysicalOperator, SharedSourceState, SourceState};
use parking_lot::Mutex;
use pintaildb_common::sort_key::{NullOrder, OrderModifiers, OrderType, SortKeys};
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

/// The chunk of a frame of chunks as they are.
fn frame_chunk(frame: Frame) -> DataChunk {
    match frame {
        Frame::Chunk(chunk) => chunk,
        Frame::Encoded(_) => panic!("an encoded frame"),
    }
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
    assert!(transport.push(ID, 0, chunk([1, 2]).into()).unwrap());
    assert!(transport.push(ID, 0, chunk([3]).into()).unwrap());
    assert!(transport.push(ID, 1, chunk([4]).into()).unwrap());
    // a frame can be read again until it is acknowledged
    for _ in 0..2 {
        let Fetch::Frame(frame) = transport.fetch(ID, 0, 0).unwrap() else {
            panic!("frame 0")
        };
        assert_eq!(values(&frame_chunk(frame)), [1, 2]);
    }
    transport.acknowledge(ID, 0, 0).unwrap();
    assert!(transport.fetch(ID, 0, 0).is_err(), "frame 0 is gone");
    let Fetch::Frame(frame) = transport.fetch(ID, 0, 1).unwrap() else {
        panic!("frame 1")
    };
    assert_eq!(values(&frame_chunk(frame)), [3]);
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
    assert!(transport.push(ID, 0, chunk([1]).into()).unwrap());
    assert!(
        !transport.push(ID, 0, chunk([2]).into()).unwrap(),
        "16 bytes held: pause"
    );
    assert!(!transport.wait_writable(ID, Duration::from_millis(1)));
    let Fetch::Frame(_) = transport.fetch(ID, 0, 0).unwrap() else {
        panic!("frame 0")
    };
    transport.acknowledge(ID, 0, 0).unwrap();
    assert!(transport.wait_writable(ID, Duration::from_millis(1)));
}

#[test]
fn producers_do_not_wait_for_a_consumer_that_left() {
    let transport = InMemoryTransport::new();
    transport.open(ID, spec(2, 1, 16)).unwrap();
    transport.push(ID, 0, chunk([1, 2]).into()).unwrap();
    assert!(!transport.push(ID, 1, chunk([3]).into()).unwrap(), "24 bytes held");
    transport.leave(ID, 0);
    // what it had not read is gone, and what comes for it is dropped; the other partition keeps its own
    assert!(transport.wait_writable(ID, Duration::from_millis(1)));
    assert!(transport.push(ID, 0, chunk([4, 5, 6]).into()).unwrap());
    assert!(!transport.push(ID, 1, chunk([7]).into()).unwrap(), "16 bytes held");
    let Fetch::Frame(frame) = transport.fetch(ID, 1, 0).unwrap() else {
        panic!("frame 0")
    };
    assert_eq!(values(&frame_chunk(frame)), [3]);
    transport.producer_done(ID).unwrap();
}

#[test]
fn a_failure_wakes_both_sides_and_keeps_its_first_message() {
    let transport = InMemoryTransport::new();
    transport.open(ID, spec(1, 1, 8)).unwrap();
    transport.push(ID, 0, chunk([1]).into()).unwrap();
    transport.fail(ID, "disk full");
    transport.fail(ID, "Exchange failed: disk full");
    assert!(transport.wait_writable(ID, Duration::from_secs(10)));
    assert!(transport.wait_readable(ID, 0, 5, Duration::from_secs(10)));
    let error = transport.fetch(ID, 0, 0).unwrap_err();
    assert_eq!(error.message, "Exchange failed: disk full");
    assert!(transport.push(ID, 0, chunk([2]).into()).is_err());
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
    let transport = Arc::new(InMemoryTransport::new());
    run_exchange_over(
        transport,
        source,
        partitioning,
        partitions,
        byte_cap,
        threads,
        consumer_fails_after,
    )
}

/// [`run_exchange`] over `transport`.
fn run_exchange_over(
    transport: Arc<InMemoryTransport>,
    source: Box<dyn PhysicalOperator>,
    partitioning: Partitioning,
    partitions: usize,
    byte_cap: usize,
    threads: usize,
    consumer_fails_after: Option<usize>,
) -> pintaildb_common::Result<Vec<Vec<i64>>> {
    let transport: Arc<dyn ExchangeTransport> = transport;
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
fn a_panicking_fragment_stops_the_others() {
    let transport = InMemoryTransport::new();
    transport.open(ID, spec(1, 1, DEFAULT_BYTE_CAP)).unwrap();
    let consumer = || -> Result<()> {
        // waits for a frame from the producer, which never comes
        while !transport.wait_readable(ID, 0, 0, Duration::from_millis(10)) {}
        match transport.fetch(ID, 0, 0) {
            Err(error) => Err(error),
            Ok(_) => panic!("the producer sent nothing"),
        }
    };
    let fragments: Vec<Fragment<'_>> = vec![Box::new(|| panic!("the producer broke")), Box::new(consumer)];
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_fragments(&transport, &[ID], fragments)
    }))
    .expect_err("the panic goes on");
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"the producer broke"));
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

/// A consumer that reads nothing until it is let go, then reads slowly.
#[derive(Debug)]
struct SlowCollect {
    types: Vec<LogicalType>,
    children: Vec<Box<dyn PhysicalOperator>>,
    values: Mutex<Vec<i64>>,
    /// set once the consumer may read
    go: Arc<(Mutex<bool>, parking_lot::Condvar)>,
}

impl PhysicalOperator for SlowCollect {
    fn name(&self) -> &'static str {
        "SLOW_COLLECT"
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
        let (go, changed) = &*self.go;
        let mut go = go.lock();
        while !*go {
            changed.wait(&mut go);
        }
        drop(go);
        std::thread::sleep(Duration::from_micros(200));
        self.values.lock().extend(values(chunk));
        Ok(())
    }
}

/// Whether `count` tasks run on the worker threads all at once, within `timeout`: each waits for the others.
fn all_workers_free(count: usize, timeout: Duration) -> bool {
    let arrived = AtomicUsize::new(0);
    let deadline = std::time::Instant::now() + timeout;
    let arrived = &arrived;
    crate::execution::workers::scoped(count, |_| {
        arrived.fetch_add(1, Ordering::SeqCst);
        while arrived.load(Ordering::SeqCst) < count {
            if std::time::Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    })
    .into_iter()
    .all(|ok| ok)
}

#[test]
fn a_slow_consumer_bounds_memory_and_leaves_the_workers_free() {
    const MORSEL_ROWS: i64 = 250;
    const MORSEL_BYTES: usize = MORSEL_ROWS as usize * 8;
    const CAP: usize = 8 * MORSEL_BYTES;
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    let source = Morsels {
        types: vec![LogicalType::BIGINT],
        chunks: Arc::new(input(200_000, MORSEL_ROWS)),
    };
    let transport = Arc::new(InMemoryTransport::new());
    let dyn_transport: Arc<dyn ExchangeTransport> = transport.clone();
    transport.open(ID, spec(1, 1, CAP)).unwrap();
    // as many producer threads as there are workers: were a paused one to hold its worker, none would be left
    let sink = PhysicalExchangeSink::new(
        Box::new(source),
        Arc::clone(&dyn_transport),
        ID,
        Partitioning::Gather,
        1,
    );
    let go = Arc::new((Mutex::new(false), parking_lot::Condvar::new()));
    let consumer = SlowCollect {
        types: vec![LogicalType::BIGINT],
        children: vec![Box::new(PhysicalExchangeSource {
            types: vec![LogicalType::BIGINT],
            transport: Arc::clone(&dyn_transport),
            id: ID,
            partition: 0,
        })],
        values: Mutex::new(Vec::new()),
        go: Arc::clone(&go),
    };
    let probe = || {
        // the producer fills the exchange and pauses; meanwhile every worker must be free for other work
        let free = all_workers_free(workers, Duration::from_secs(20));
        let (flag, changed) = &*go;
        *flag.lock() = true;
        changed.notify_all();
        assert!(free, "a producer waiting for a slow consumer held a worker thread");
        Ok(())
    };
    let fragments: Vec<Fragment<'_>> = vec![
        Box::new(|| execute_plan_with(&sink, workers)),
        Box::new(|| execute_plan_with(&consumer, 1)),
        Box::new(probe),
    ];
    run_fragments(dyn_transport.as_ref(), &[ID], fragments).unwrap();
    assert_eq!(sorted(consumer.values.into_inner()), (0..200_000).collect::<Vec<_>>());
    // a producer thread stops at the end of its morsel, so each may send up to one morsel past the cap
    let peak = transport.peak_bytes(ID).unwrap();
    assert!(
        peak <= CAP + workers * MORSEL_BYTES,
        "held {peak} bytes, past the cap of {CAP} and one morsel for each of {workers} threads"
    );
    transport.close(ID);
}

const ASC: OrderModifiers = OrderModifiers::ASC_NULLS_LAST;

/// The sort keys of the BIGINT `values` under `order`.
fn keys_of(values: impl IntoIterator<Item = i64>, order: OrderModifiers) -> SortKeys {
    let chunk = chunk(values);
    let mut keys = SortKeys::empty(0);
    keys.append(&[(chunk.column(0), order)], chunk.len()).unwrap();
    keys
}

#[test]
fn range_bounds_split_a_sample_into_equal_parts() {
    let sample = keys_of((0..1000).rev(), ASC);
    let ranges = RangeBounds::from_sample(vec![(0, ASC)], &sample, 4);
    let expected: Vec<Vec<u8>> = keys_of([250, 500, 750], ASC).iter().map(<[u8]>::to_vec).collect();
    assert_eq!(ranges.bounds, expected);
    assert_eq!(
        ranges
            .partitions(&chunk([-5, 0, 249, 250, 499, 500, 750, 10_000]), 8)
            .unwrap(),
        vec![0, 0, 0, 1, 1, 2, 3, 3]
    );
    // keys that repeat give one bound; their rows meet in one partition, and the last partitions get none
    let repeated = RangeBounds::from_sample(vec![(0, ASC)], &keys_of([7; 100], ASC), 4);
    assert_eq!(repeated.bounds.len(), 1);
    assert_eq!(repeated.partitions(&chunk([6, 7, 8]), 3).unwrap(), vec![0, 1, 1]);
    // no sample: one range
    let none = RangeBounds::from_sample(vec![(0, ASC)], &SortKeys::empty(0), 4);
    assert!(none.bounds.is_empty());
    assert_eq!(none.partitions(&chunk([1, 2]), 2).unwrap(), vec![0, 0]);
}

#[test]
fn range_bounds_follow_desc_and_nulls_first() {
    let order = OrderModifiers::new(OrderType::Descending, NullOrder::NullsFirst);
    let ranges = RangeBounds::from_sample(vec![(0, order)], &keys_of(0..100, order), 2);
    let mut rows = DataChunk::with_capacity(&[LogicalType::BIGINT], 4);
    for value in [
        Value::bigint(10),
        Value::null(LogicalType::BIGINT),
        Value::bigint(90),
        Value::bigint(40),
    ] {
        rows.append_row(&[value]).unwrap();
    }
    // descending, the bound is 49: the values above it come first, and NULL before them all
    assert_eq!(ranges.partitions(&rows, 4).unwrap(), vec![1, 0, 0, 1]);
}

#[test]
fn a_range_exchange_puts_its_partitions_in_key_order() {
    let source = Morsels {
        types: vec![LogicalType::BIGINT],
        chunks: Arc::new(input(40_000, 250)),
    };
    // a sample of every 97th value, as a planner would take
    let ranges = RangeBounds::from_sample(vec![(0, ASC)], &keys_of((0..40_000).step_by(97), ASC), 4);
    let partitions = run_exchange(Box::new(source), Partitioning::Range(ranges), 4, 2_000, 4, None).unwrap();
    let mut read = Vec::new();
    for partition in &partitions {
        let partition = sorted(partition.clone());
        assert!(
            (9_000..11_000).contains(&partition.len()),
            "about a quarter each: {}",
            partition.len()
        );
        if let (Some(last), Some(first)) = (read.last(), partition.first()) {
            assert!(last < first, "partitions overlap at {last} and {first}");
        }
        read.extend(partition);
    }
    assert_eq!(read, (0..40_000).collect::<Vec<_>>());
}

#[test]
fn a_round_robin_exchange_deals_rows_out_evenly() {
    // one value over and over: a hash exchange would put every row in one partition
    let source = Morsels {
        types: vec![LogicalType::BIGINT],
        chunks: Arc::new((0..100).map(|_| chunk(std::iter::repeat_n(7, 301))).collect()),
    };
    let partitions = run_exchange(Box::new(source), Partitioning::RoundRobin, 4, 2_000, 4, None).unwrap();
    let counts: Vec<usize> = partitions.iter().map(Vec::len).collect();
    assert_eq!(counts.iter().sum::<usize>(), 30_100);
    // each chunk starts where the one before stopped, so no partition gets more than one row more than another
    assert!(
        counts.iter().max().unwrap() - counts.iter().min().unwrap() <= 1,
        "{counts:?}"
    );
}

/// A transport whose producers encode frames of about `target_bytes`.
fn encoded(target_bytes: usize, compression: StreamCompression) -> Arc<InMemoryTransport> {
    Arc::new(InMemoryTransport::encoded(FrameEncoding {
        target_bytes,
        compression,
    }))
}

#[test]
fn encoded_frames_carry_every_partitioning() {
    for compression in [
        StreamCompression::None,
        StreamCompression::Lz4,
        StreamCompression::Adaptive {
            link_bytes_per_second: compression::gigabits(1.0),
        },
    ] {
        for threads in [1, 4] {
            let source = || -> Box<dyn PhysicalOperator> {
                Box::new(Morsels {
                    types: vec![LogicalType::BIGINT],
                    chunks: Arc::new(input(20_000, 250)),
                })
            };
            let hash = run_exchange_over(
                encoded(3_000, compression),
                source(),
                Partitioning::Hash(vec![0]),
                3,
                8_000,
                threads,
                None,
            )
            .unwrap();
            check_hash_partitions(&hash, 20_000);
            let ranges = RangeBounds::from_sample(vec![(0, ASC)], &keys_of((0..20_000).step_by(50), ASC), 3);
            let range = run_exchange_over(
                encoded(3_000, compression),
                source(),
                Partitioning::Range(ranges),
                3,
                8_000,
                threads,
                None,
            )
            .unwrap();
            assert_eq!(
                range.into_iter().flat_map(sorted).collect::<Vec<_>>(),
                (0..20_000).collect::<Vec<_>>()
            );
            let all = (0..20_000).collect::<Vec<_>>();
            let broadcast = run_exchange_over(
                encoded(3_000, compression),
                source(),
                Partitioning::Broadcast,
                3,
                8_000,
                threads,
                None,
            )
            .unwrap();
            assert!(broadcast.into_iter().all(|p| sorted(p) == all));
            let gather = run_exchange_over(
                encoded(3_000, compression),
                source(),
                Partitioning::Gather,
                1,
                8_000,
                threads,
                None,
            )
            .unwrap();
            assert_eq!(sorted(gather.into_iter().next().unwrap()), all);
        }
    }
}

#[test]
fn encoded_frames_pack_chunks_and_count_their_exact_bytes() {
    let transport = encoded(4_000, StreamCompression::None);
    let dyn_transport: Arc<dyn ExchangeTransport> = transport.clone();
    transport.open(ID, spec(1, 1, DEFAULT_BYTE_CAP)).unwrap();
    let source = PhysicalChunkScan {
        types: vec![LogicalType::BIGINT],
        chunks: Arc::new(input(10_000, 100)),
    };
    let sink = PhysicalExchangeSink::new(
        Box::new(source),
        Arc::clone(&dyn_transport),
        ID,
        Partitioning::Gather,
        1,
    );
    execute_plan_with(&sink, 1).unwrap();
    let statistics = transport.statistics(ID).unwrap()[0];
    assert_eq!(statistics.rows, 10_000);
    // 100 chunks of 800 bytes, about five to a frame
    assert!((18..=25).contains(&statistics.frames), "{} frames", statistics.frames);
    let mut read = 0;
    let mut bytes = 0;
    for sequence in 0..statistics.frames {
        let Fetch::Frame(Frame::Encoded(frame)) = transport.fetch(ID, 0, sequence).unwrap() else {
            panic!("an encoded frame")
        };
        bytes += frame.bytes.len() as u64;
        read += pintaildb_common::vector::codec::decode_frame(&frame.bytes, &[LogicalType::BIGINT])
            .unwrap()
            .iter()
            .map(DataChunk::len)
            .sum::<usize>();
    }
    assert_eq!(read, 10_000);
    assert_eq!(bytes, statistics.bytes, "the cap counts the frames' own bytes");
    transport.close(ID);
}

#[test]
fn a_stream_compresses_only_when_the_link_is_the_limit() {
    // how many frames of a gather exchange of about 400,000 BIGINTs (3.2 MB) went compressed, of how many, over a
    // link of `gbit`: a few values over and over, which LZ4 shrinks several times, or scrambled ones, which it can't
    let compressed = |gbit: f64, repeating: bool| -> (u64, u64) {
        let transport = encoded(
            64 << 10,
            StreamCompression::Adaptive {
                link_bytes_per_second: compression::gigabits(gbit),
            },
        );
        let dyn_transport: Arc<dyn ExchangeTransport> = transport.clone();
        transport.open(ID, spec(1, 1, DEFAULT_BYTE_CAP)).unwrap();
        let source = PhysicalChunkScan {
            types: vec![LogicalType::BIGINT],
            chunks: Arc::new(
                (0..400_000i64)
                    .step_by(2_048)
                    .map(|start| {
                        chunk((start..start + 2_048).map(|v| {
                            if repeating {
                                v % 16
                            } else {
                                // every byte scrambled
                                v.wrapping_mul(0x9E37_79B9_7F4A_7C15_u64 as i64)
                            }
                        }))
                    })
                    .collect(),
            ),
        };
        let sink = PhysicalExchangeSink::new(Box::new(source), dyn_transport, ID, Partitioning::Gather, 1);
        execute_plan_with(&sink, 1).unwrap();
        let frames = transport.statistics(ID).unwrap()[0].frames;
        let lz4 = (0..frames)
            .filter(|&sequence| {
                let Fetch::Frame(Frame::Encoded(frame)) = transport.fetch(ID, 0, sequence).unwrap() else {
                    panic!("an encoded frame")
                };
                frame.compression() == Compression::Lz4
            })
            .count() as u64;
        transport.close(ID);
        (lz4, frames)
    };
    // the stream times LZ4 with the clock, and a busy machine may stop it meanwhile: over 1,000 bytes per second only a
    // pause of a minute would make LZ4 the slower one
    let slow = 8e-6;
    let (lz4, frames) = compressed(slow, true);
    assert!(frames >= 40, "{frames} frames");
    assert_eq!(lz4, frames, "every frame compressed over a slow link");
    // no core compresses 1 TB/s; the stream measures on part of a frame and sends it plain
    assert_eq!(compressed(8_000.0, true).0, 0);
    // data that hardly compresses doesn't pay even over a slow link
    assert_eq!(compressed(slow, false).0, 0);
}

/// What a test has a sink do.
type Happens = fn() -> Result<()>;

/// A sink that threads share, which keeps the values of each batch.
#[derive(Debug)]
struct CollectBatches {
    types: Vec<LogicalType>,
    children: Vec<Box<dyn PhysicalOperator>>,
    batches: Mutex<BTreeMap<usize, Vec<i64>>>,
    /// how many threads gave their rows
    threads: AtomicUsize,
    /// what happens at this value
    at: Option<(i64, Happens)>,
}

impl CollectBatches {
    fn of_partition(transport: &Arc<dyn ExchangeTransport>, id: ExchangeId, partition: usize) -> Self {
        let types = vec![LogicalType::BIGINT];
        Self {
            types: types.clone(),
            children: vec![Box::new(PhysicalExchangeSource {
                types,
                transport: Arc::clone(transport),
                id,
                partition,
            })],
            batches: Mutex::default(),
            threads: AtomicUsize::new(0),
            at: None,
        }
    }

    /// The values in the order of their batches.
    fn values(&self) -> Vec<i64> {
        self.batches.lock().values().flatten().copied().collect()
    }
}

impl PhysicalOperator for CollectBatches {
    fn name(&self) -> &'static str {
        "COLLECT_BATCHES"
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
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        self.batches.lock().entry(0).or_default().extend(values(chunk));
        Ok(())
    }
    fn parallel_sink(&self) -> bool {
        true
    }
    fn local_sink_state(&self) -> LocalSinkState {
        Box::new(BTreeMap::<usize, Vec<i64>>::new())
    }
    fn sink_local(&self, local: &mut LocalSinkState, batch: usize, chunk: &DataChunk) -> Result<()> {
        let local = local.downcast_mut::<BTreeMap<usize, Vec<i64>>>().unwrap();
        let values = values(chunk);
        if let Some((at, happens)) = self.at
            && values.contains(&at)
        {
            happens()?;
        }
        assert!(
            local.last_key_value().is_none_or(|(last, _)| *last <= batch),
            "a thread's batches only grow"
        );
        local.entry(batch).or_default().extend(values);
        Ok(())
    }
    fn combine_local(&self, local: LocalSinkState) -> Result<()> {
        let local = *local.downcast::<BTreeMap<usize, Vec<i64>>>().unwrap();
        if !local.is_empty() {
            self.threads.fetch_add(1, Ordering::Relaxed);
        }
        for (batch, values) in local {
            let before = self.batches.lock().insert(batch, values);
            assert!(before.is_none(), "one thread reads a frame");
        }
        Ok(())
    }
}

fn pool_threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

#[test]
fn threads_that_share_a_partition_keep_its_order() {
    for encoded in [false, true] {
        for threads in [1, 2, 4] {
            let transport: Arc<dyn ExchangeTransport> = Arc::new(if encoded {
                InMemoryTransport::encoded(FrameEncoding {
                    target_bytes: 4 << 10,
                    compression: StreamCompression::None,
                })
            } else {
                InMemoryTransport::new()
            });
            // all is there before it is read, so that every thread finds some
            transport.open(ID, spec(1, 1, usize::MAX)).unwrap();
            let source = PhysicalChunkScan {
                types: vec![LogicalType::BIGINT],
                chunks: Arc::new(input(300_000, 500)),
            };
            let sink = PhysicalExchangeSink::new(Box::new(source), Arc::clone(&transport), ID, Partitioning::Gather, 1);
            execute_plan_with(&sink, 1).unwrap();
            let consumer = CollectBatches::of_partition(&transport, ID, 0);
            run_fragments(
                transport.as_ref(),
                &[ID],
                vec![Box::new(|| execute_plan_with(&consumer, threads))],
            )
            .unwrap();
            assert_eq!(consumer.values(), (0..300_000).collect::<Vec<_>>(), "{threads} threads");
            assert!(consumer.threads.load(Ordering::Relaxed) <= threads);
        }
    }
}

/// Two exchanges one after the other, both with little room, whose readers may each use more threads than there are.
#[test]
fn more_readers_than_threads_leave_some_to_the_writers() {
    const SECOND: ExchangeId = ExchangeId { query: 1, exchange: 1 };
    const PARTITIONS: usize = 3;
    let threads = pool_threads() + 3;
    let transport: Arc<dyn ExchangeTransport> = Arc::new(InMemoryTransport::new());
    transport.open(ID, spec(PARTITIONS, 1, 4_000)).unwrap();
    transport.open(SECOND, spec(PARTITIONS, PARTITIONS, 4_000)).unwrap();
    let source = Morsels {
        types: vec![LogicalType::BIGINT],
        chunks: Arc::new(input(200_000, 250)),
    };
    let hash = || Partitioning::Hash(vec![0]);
    let first = PhysicalExchangeSink::new(Box::new(source), Arc::clone(&transport), ID, hash(), PARTITIONS);
    let between: Vec<PhysicalExchangeSink> = (0..PARTITIONS)
        .map(|partition| {
            let source = PhysicalExchangeSource {
                types: vec![LogicalType::BIGINT],
                transport: Arc::clone(&transport),
                id: ID,
                partition,
            };
            PhysicalExchangeSink::new(
                Box::new(source),
                Arc::clone(&transport),
                SECOND,
                Partitioning::RoundRobin,
                PARTITIONS,
            )
        })
        .collect();
    let last: Vec<CollectBatches> = (0..PARTITIONS)
        .map(|partition| CollectBatches::of_partition(&transport, SECOND, partition))
        .collect();
    let mut fragments: Vec<Fragment<'_>> = vec![Box::new(|| execute_plan_with(&first, threads))];
    for sink in &between {
        fragments.push(Box::new(move || execute_plan_with(sink, threads)));
    }
    for sink in &last {
        fragments.push(Box::new(move || execute_plan_with(sink, threads)));
    }
    run_fragments(transport.as_ref(), &[ID, SECOND], fragments).unwrap();
    let all = last.iter().flat_map(CollectBatches::values).collect();
    assert_eq!(sorted(all), (0..200_000).collect::<Vec<_>>());
}

#[test]
fn readers_hold_no_thread_while_they_wait() {
    let threads = pool_threads();
    let transport: Arc<dyn ExchangeTransport> = Arc::new(InMemoryTransport::new());
    transport.open(ID, spec(1, 1, DEFAULT_BYTE_CAP)).unwrap();
    let consumer = CollectBatches::of_partition(&transport, ID, 0);
    let producer = || {
        // the readers have had frames, and wait for more
        for value in 0..64 {
            transport.push(ID, 0, chunk([value]).into())?;
        }
        while !matches!(transport.fetch(ID, 0, 64), Ok(Fetch::NotReady)) || consumer_behind(&transport) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let free = all_workers_free(threads, Duration::from_secs(20));
        transport.push(ID, 0, chunk([64]).into())?;
        transport.producer_done(ID)?;
        assert!(free, "a reader without rows held a thread");
        Ok(())
    };
    run_fragments(
        transport.as_ref(),
        &[ID],
        vec![Box::new(|| execute_plan_with(&consumer, threads)), Box::new(producer)],
    )
    .unwrap();
    assert_eq!(consumer.values(), (0..65).collect::<Vec<_>>());
}

/// Whether the reader of partition 0 has not taken the first 64 frames yet: those it took can't be fetched again.
fn consumer_behind(transport: &Arc<dyn ExchangeTransport>) -> bool {
    transport.fetch(ID, 0, 63).is_ok()
}

/// The result of a query whose producer goes on for ever and whose readers do `at` at value 1000.
fn endless(at: Happens) -> Result<()> {
    let transport: Arc<dyn ExchangeTransport> = Arc::new(InMemoryTransport::new());
    transport.open(ID, spec(1, 1, 800)).unwrap();
    let mut consumer = CollectBatches::of_partition(&transport, ID, 0);
    consumer.at = Some((1000, at));
    let producer = || {
        for value in 0.. {
            if !transport.push(ID, 0, chunk([value]).into())? {
                wait_writable(transport.as_ref(), ID)?;
            }
        }
        Ok(())
    };
    run_fragments(
        transport.as_ref(),
        &[ID],
        vec![Box::new(|| execute_plan_with(&consumer, 4)), Box::new(producer)],
    )
}

#[test]
fn a_reader_that_fails_or_panics_ends_the_query() {
    let error = endless(|| Err(Error::new(ErrorKind::Executor, "the reader broke"))).unwrap_err();
    assert_eq!(error.message, "the reader broke");
    let panic = std::panic::catch_unwind(|| endless(|| panic!("the reader panicked")));
    assert!(panic.is_err(), "the panic goes on");
}

/// A reader that has all it needs ends the one that waits for more at once, and the producer needs no room any longer.
#[test]
fn a_partition_that_was_left_is_not_waited_for() {
    let transport = InMemoryTransport::new();
    transport.open(ID, spec(2, 1, 8)).unwrap();
    std::thread::scope(|scope| {
        let waits = scope.spawn(|| transport.wait_readable(ID, 0, 0, Duration::from_secs(60)));
        std::thread::sleep(Duration::from_millis(20));
        transport.leave(ID, 0);
        assert!(waits.join().unwrap());
    });
    assert!(
        transport.wait_readable(ID, 0, 0, Duration::from_secs(60)),
        "also after it"
    );
    assert!(
        transport.push(ID, 0, chunk([1, 2, 3]).into()).unwrap(),
        "nothing is held"
    );
    assert!(
        !transport.wait_readable(ID, 1, 0, Duration::ZERO),
        "the other is read still"
    );
}

/// Two producers: the frames of each arrive in its order, and every thread's batches only grow, which the sink checks.
#[test]
fn the_frames_of_each_producer_stay_in_order() {
    let transport: Arc<dyn ExchangeTransport> = Arc::new(InMemoryTransport::new());
    transport.open(ID, spec(1, 2, 2_000)).unwrap();
    let consumer = CollectBatches::of_partition(&transport, ID, 0);
    let transport = &transport;
    let producer = |first: i64| {
        move || {
            for value in (first..20_000).step_by(2) {
                if !transport.push(ID, 0, chunk([value]).into())? {
                    wait_writable(transport.as_ref(), ID)?;
                }
            }
            transport.producer_done(ID)
        }
    };
    run_fragments(
        transport.as_ref(),
        &[ID],
        vec![
            Box::new(|| execute_plan_with(&consumer, 4)),
            Box::new(producer(0)),
            Box::new(producer(1)),
        ],
    )
    .unwrap();
    let (even, odd): (Vec<i64>, Vec<i64>) = consumer.values().into_iter().partition(|value| value % 2 == 0);
    assert_eq!(even, (0..20_000).step_by(2).collect::<Vec<_>>());
    assert_eq!(odd, (1..20_000).step_by(2).collect::<Vec<_>>());
}

/// A source that always has another frame.
#[derive(Debug)]
struct Endless(Vec<LogicalType>);

impl PhysicalOperator for Endless {
    fn name(&self) -> &'static str {
        "ENDLESS"
    }
    fn types(&self) -> &[LogicalType] {
        &self.0
    }
    fn is_source(&self) -> bool {
        true
    }
    fn arriving_source(&self) -> Option<&dyn ArrivingSource> {
        Some(self)
    }
}

impl ArrivingSource for Endless {
    fn take(&self, number: usize) -> Result<Arrival> {
        Ok(Arrival::Frame(chunk([number as i64]).into()))
    }
    fn wait(&self, _number: usize, _timeout: Duration) {}
    fn leave(&self) {}
    fn chunks(&self, frame: Frame) -> Result<Vec<DataChunk>> {
        Ok(vec![frame_chunk(frame)])
    }
}

/// A sink that pauses the thread of batch 100, and then does `resume` on the pipeline's own thread.
#[derive(Debug)]
struct PausesOnce {
    children: Vec<Box<dyn PhysicalOperator>>,
    resume: Happens,
}

impl PhysicalOperator for PausesOnce {
    fn name(&self) -> &'static str {
        "PAUSES_ONCE"
    }
    fn types(&self) -> &[LogicalType] {
        self.children[0].types()
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.children
    }
    fn is_sink(&self) -> bool {
        true
    }
    fn parallel_sink(&self) -> bool {
        true
    }
    fn local_sink_state(&self) -> LocalSinkState {
        Box::new(false)
    }
    fn sink_local(&self, local: &mut LocalSinkState, batch: usize, _chunk: &DataChunk) -> Result<()> {
        *local.downcast_mut::<bool>().unwrap() = batch == 100;
        Ok(())
    }
    fn combine_local(&self, _local: LocalSinkState) -> Result<()> {
        Ok(())
    }
    fn pause_local(&self, local: &mut LocalSinkState) -> bool {
        std::mem::take(local.downcast_mut::<bool>().unwrap())
    }
    fn wait_resume(&self) -> Result<()> {
        (self.resume)()
    }
}

/// What only the pipeline's own thread sees stops the readers, which would never run out of frames.
#[test]
fn an_error_of_the_thread_that_waits_stops_the_readers() {
    let run = |resume: Happens| {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let sink = PausesOnce {
                children: vec![Box::new(Endless(vec![LogicalType::BIGINT]))],
                resume,
            };
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute_plan_with(&sink, 4)));
            done.send(ran.map_err(|_| "panicked")).unwrap();
        });
        finished
            .recv_timeout(Duration::from_secs(60))
            .expect("the readers stop")
    };
    let failed = run(|| Err(Error::new(ErrorKind::Executor, "only here"))).unwrap();
    assert_eq!(failed.unwrap_err().message, "only here");
    assert_eq!(run(|| panic!("only here")).unwrap_err(), "panicked");
}

/// Fragments that one of the shared threads starts don't use them, as all of these could wait for fragments.
#[test]
fn fragments_a_shared_thread_waits_for_run_without_the_others() {
    let run = || {
        let transport: Arc<dyn ExchangeTransport> = Arc::new(InMemoryTransport::new());
        transport.open(ID, spec(1, 1, 4_000)).unwrap();
        let source = Morsels {
            types: vec![LogicalType::BIGINT],
            chunks: Arc::new(input(20_000, 250)),
        };
        let sink = PhysicalExchangeSink::new(Box::new(source), Arc::clone(&transport), ID, Partitioning::Gather, 1);
        let mut consumer = CollectBatches::of_partition(&transport, ID, 0);
        consumer.at = Some((1000, || match crate::execution::workers::has_own_threads() {
            true => Ok(()),
            false => Err(Error::new(ErrorKind::Executor, "on a shared thread")),
        }));
        run_fragments(
            transport.as_ref(),
            &[ID],
            vec![
                Box::new(|| execute_plan_with(&sink, 4)),
                Box::new(|| execute_plan_with(&consumer, 4)),
            ],
        )
        .map(|()| sorted(consumer.values()))
    };
    let below = crate::execution::workers::scoped(1, |_| run()).remove(0);
    assert_eq!(below.unwrap(), (0..20_000).collect::<Vec<_>>());
    assert_eq!(run().unwrap_err().message, "on a shared thread", "elsewhere they do");
}
