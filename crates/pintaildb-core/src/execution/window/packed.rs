//! Rows sorted by one number each, which has the values of the window's partitions and orders and the row: no sort keys
//! are made where those are columns of integers, decimals, dates or times whose values are near enough to each other, or
//! of texts: those that differ in few bytes are sorted by these, and the others by their places among the different ones.

use super::frame_index::written;
use super::{Sorted, parts_of, per_chunk, ranges, sort_entries};
use crate::execution::workers;
use crate::function::aggregates::ordered_as_stored;
use crate::planner::expression::{BoundExprKind, BoundWindow};
use hashbrown::HashTable;
use hashbrown::hash_table::Entry;
use pintaildb_common::Result;
use pintaildb_common::hash::hash_bytes;
use pintaildb_common::sort_key::{NullOrder, OrderModifiers, OrderType, SortKeys};
use pintaildb_common::types::{LogicalTypeId, PhysicalType};
use pintaildb_common::vector::{DataChunk, UnifiedFormat, Vector};

/// The numbers rows are sorted by.
pub(super) trait Word: Copy + Ord + Send + Sync + Default {
    /// The last bits of `bits`.
    fn of(bits: u128) -> Self;
    fn bits(self) -> u128;
    /// This with the bits of `code` from `shift` on, where it has none yet.
    fn with(self, code: u128, shift: u32) -> Self;
}

macro_rules! word {
    ($($t:ty),*) => {$(
        impl Word for $t {
            #[inline]
            fn of(bits: u128) -> Self {
                bits as Self
            }
            #[inline]
            fn bits(self) -> u128 {
                self as u128
            }
            #[inline]
            fn with(self, code: u128, shift: u32) -> Self {
                self | (code as Self) << shift
            }
        }
    )*};
}
word!(u64, u128);

/// Runs `$body` with `$t` as the type `$column` stores its integers as.
macro_rules! with_integer {
    ($column:expr, $t:ident => $body:expr) => {
        with_integer!(@ $column, $t, $body, Int8 => i8, Int16 => i16, Int32 => i32, Int64 => i64, Int128 => i128,
            UInt8 => u8, UInt16 => u16, UInt32 => u32, UInt64 => u64)
    };
    (@ $column:expr, $t:ident, $body:expr, $($physical:ident => $native:ty),*) => {
        match $column.physical_type() {
            $(PhysicalType::$physical => {
                type $t = $native;
                $body
            })*
            other => unreachable!("{other:?} is not one of the integers"),
        }
    };
}

/// The values a column has.
#[derive(Clone, Copy, Default)]
struct Values {
    /// the least and the greatest
    bounds: Option<(i128, i128)>,
    nulls: bool,
}

impl Values {
    fn of(column: &Vector, count: usize) -> Self {
        let validity = column.validity();
        let nulls = !validity.all_valid() && (0..count).any(|row| !validity.is_valid(row));
        // `T` is `i128` itself for some columns
        #[allow(clippy::unnecessary_cast)]
        let bounds = with_integer!(column, T => {
            let data = &column.data::<T>()[..count];
            if nulls {
                let values = || (0..count).filter(|&row| validity.is_valid(row)).map(|row| data[row]);
                values().min().zip(values().max())
            } else {
                data.iter().copied().min().zip(data.iter().copied().max())
            }
            .map(|(least, greatest)| (least as i128, greatest as i128))
        });
        Self { bounds, nulls }
    }

    fn and(self, other: Self) -> Self {
        let bounds = match (self.bounds, other.bounds) {
            (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
            (a, b) => a.or(b),
        };
        Self {
            bounds,
            nulls: self.nulls || other.nulls,
        }
    }
}

/// The first texts of a column, where they have few enough bytes and those that differ are few.
struct Texts {
    /// the bytes of one of them, then 0
    first: [u8; Self::BYTES],
    /// the bits in which the bytes of others differ from its own
    differs: [u8; Self::BYTES],
    /// the lengths of the shortest and the longest one
    lengths: Option<(usize, usize)>,
    nulls: bool,
}

impl Texts {
    const BYTES: usize = 64;
    /// the most bytes they can differ in: more leave no room for the row
    const PLACES: usize = 16;

    fn none() -> Self {
        Self {
            first: [0; Self::BYTES],
            differs: [0; Self::BYTES],
            lengths: None,
            nulls: false,
        }
    }

    /// `None` where one is longer, or too many bytes differ.
    fn of(column: &UnifiedFormat, count: usize) -> Option<Self> {
        let mut texts = Self::none();
        for row in 0..count {
            if !column.validity.is_valid(column.sel.get(row)) {
                texts.nulls = true;
                continue;
            }
            let text = column.str_at(row);
            let length = text.len();
            if length > Self::BYTES {
                return None;
            }
            match &mut texts.lengths {
                Some((shortest, longest)) => {
                    *shortest = length.min(*shortest);
                    *longest = length.max(*longest);
                }
                lengths => {
                    *lengths = Some((length, length));
                    texts.first[..length].copy_from_slice(text);
                }
            }
            for ((differs, byte), first) in texts.differs.iter_mut().zip(text).zip(&texts.first) {
                *differs |= byte ^ first;
            }
        }
        (texts.places().count() <= Self::PLACES).then_some(texts)
    }

    fn and(mut self, other: &Self) -> Self {
        self.nulls |= other.nulls;
        match (self.lengths, other.lengths) {
            (_, None) => self,
            (None, _) => Self {
                nulls: self.nulls,
                ..*other
            },
            (Some(own), Some(others)) => {
                for at in 0..Self::BYTES {
                    self.differs[at] |= other.differs[at] | (self.first[at] ^ other.first[at]);
                }
                self.lengths = Some((own.0.min(others.0), own.1.max(others.1)));
                self
            }
        }
    }

    /// Where they differ: in a byte, or as one has ended and another one has not.
    fn places(&self) -> impl Iterator<Item = usize> {
        let (shortest, longest) = self.lengths.unwrap_or((0, 0));
        (0..longest).filter(move |&at| at >= shortest || self.differs[at] != 0)
    }
}

/// What a text has at a place: its byte and 1, or 0 past its end, which comes before all bytes.
#[inline]
fn byte_at(text: &[u8], place: usize) -> usize {
    text.get(place).map_or(0, |byte| usize::from(*byte) + 1)
}

/// How many different things [`byte_at`] gives.
const BYTES_AT: usize = 257;

/// How the texts of a column become numbers that order as they do: those of what each has at the places they differ in,
/// the first place in the first bits.
struct TextCodes {
    places: Vec<TextPlace>,
    /// where NULL or not has a bit, and whether NULL has 1 there
    null: Option<(u32, bool)>,
    bits: u32,
}

struct TextPlace {
    place: usize,
    /// the number of each thing that texts have at the place, in the bits it takes
    codes: Box<[u128; BYTES_AT]>,
}

impl TextCodes {
    /// Texts whose numbers take more bits have places among each other, which take fewer.
    const BITS: u32 = 40;

    /// `seen` has for each of the `places` whether a text has each thing there. The numbers start at the bit `shift`.
    fn new(places: &[usize], seen: &[[bool; BYTES_AT]], nulls: bool, modifiers: OrderModifiers, shift: u32) -> Self {
        let descending = modifiers.order == OrderType::Descending;
        let mut taken = shift;
        let mut codes = Vec::with_capacity(places.len());
        for (&place, seen) in places.iter().zip(seen).rev() {
            let last = (seen.iter().filter(|&&seen| seen).count() as u128).saturating_sub(1);
            let mut place_codes = Box::new([0; BYTES_AT]);
            let things = (0..BYTES_AT).filter(|&thing| seen[thing]);
            for (number, thing) in (0..).zip(things) {
                let number = if descending { last - number } else { number };
                // without bits to take, or past the last ones: the caller looks at how many there are
                place_codes[thing] = number.checked_shl(taken).unwrap_or(0);
            }
            taken += u128::BITS - last.leading_zeros();
            codes.push(TextPlace {
                place,
                codes: place_codes,
            });
        }
        let null = nulls.then(|| (taken, modifiers.nulls == NullOrder::NullsLast));
        Self {
            places: codes,
            null,
            bits: taken + u32::from(nulls) - shift,
        }
    }

    fn add<W: Word>(&self, column: &UnifiedFormat, entries: &mut [W]) {
        for (row, entry) in entries.iter_mut().enumerate() {
            let valid = column.validity.is_valid(column.sel.get(row));
            if valid {
                let text = column.str_at(row);
                let code = (self.places.iter()).fold(0, |code, place| code | place.codes[byte_at(text, place.place)]);
                *entry = entry.with(code, 0);
            }
            if let Some((bit, null)) = self.null {
                *entry = entry.with(u128::from(valid != null), bit);
            }
        }
    }
}

/// The numbers of the rows of a column of texts: the place of each text among the different ones.
struct Ranks {
    /// by chunk
    numbers: Vec<Vec<u32>>,
    bits: u32,
    shift: u32,
}

/// The texts of some chunks, by hash.
struct Distinct<'a> {
    /// which of the different texts each row has, by chunk; [`NULL`] for none
    ids: Vec<Vec<u32>>,
    texts: Vec<(u64, &'a [u8])>,
}

/// The id of NULL, which no text has: there are fewer rows.
const NULL: u32 = u32::MAX;

impl<'a> Distinct<'a> {
    /// `None` where `few` asks for texts that most rows share with others, and they do not.
    fn of(chunks: &'a [(usize, Vec<Found>)], at: usize, few: bool) -> Result<Option<Self>> {
        let mut table: HashTable<u32> = HashTable::new();
        let mut texts: Vec<(u64, &[u8])> = Vec::new();
        let mut ids = Vec::with_capacity(chunks.len());
        let mut rows = 0;
        for (count, read) in chunks {
            crate::execution::interrupt::check()?;
            let column = read[at].texts();
            let of = |row: usize| {
                if !column.validity.is_valid(column.sel.get(row)) {
                    return NULL;
                }
                let text = column.str_at(row);
                let hash = hash_bytes(text);
                let is_text = |&id: &u32| texts[id as usize] == (hash, text);
                match table.entry(hash, is_text, |&id| texts[id as usize].0) {
                    Entry::Occupied(id) => *id.get(),
                    Entry::Vacant(place) => {
                        let id = texts.len() as u32;
                        place.insert(id);
                        texts.push((hash, text));
                        id
                    }
                }
            };
            ids.push((0..*count).map(of).collect());
            rows += count;
            if few && texts.len() > rows / 2 + MANY_TEXTS {
                return Ok(None);
            }
        }
        Ok(Some(Self { ids, texts }))
    }
}

/// So many different texts are few among any number of rows.
const MANY_TEXTS: usize = 1 << 10;

impl Ranks {
    /// Of the column `at`, whose numbers start at the bit `shift`. `None` as [`Distinct::of`].
    fn new(
        found: &[(usize, Vec<Found>)],
        at: usize,
        modifiers: OrderModifiers,
        shift: u32,
        few: bool,
        threads: usize,
    ) -> Result<Option<Self>> {
        // the hashes of a share of the texts start with the same bits
        const SHARE_BITS: u32 = 4;
        let ranges = ranges(found.len(), threads);
        let distinct = workers::parts(threads, ranges.len(), |range| {
            Distinct::of(&found[ranges[range].clone()], at, few)
        })?;
        let Some(distinct) = distinct.into_iter().collect::<Option<Vec<Distinct>>>() else {
            return Ok(None);
        };
        // threads find the texts that several ranges have, each those of some hashes: the different texts of a share,
        // and by range the texts it has of them with the place of each there
        let shares = workers::parts(threads, 1 << SHARE_BITS, |share| {
            let mut table: HashTable<u32> = HashTable::new();
            let mut texts: Vec<(u64, &[u8])> = Vec::new();
            let mut places = Vec::with_capacity(distinct.len());
            for distinct in &distinct {
                crate::execution::interrupt::check()?;
                let mut own: Vec<(u32, u32)> = Vec::new();
                for (id, &(hash, text)) in distinct.texts.iter().enumerate() {
                    if hash >> (u64::BITS - SHARE_BITS) != share as u64 {
                        continue;
                    }
                    // the table looks at the first bits of a hash too, which these have in common
                    let turned = hash.rotate_left(SHARE_BITS);
                    let is_text = |&place: &u32| texts[place as usize] == (hash, text);
                    let hash_of = |&place: &u32| texts[place as usize].0.rotate_left(SHARE_BITS);
                    let place = match table.entry(turned, is_text, hash_of) {
                        Entry::Occupied(place) => *place.get(),
                        Entry::Vacant(vacant) => {
                            let place = texts.len() as u32;
                            vacant.insert(place);
                            texts.push((hash, text));
                            place
                        }
                    };
                    own.push((id as u32, place));
                }
                places.push(own);
            }
            Ok((texts, places))
        })?;
        // all different texts in order: by their first bytes, then by all, with where each is among the shares
        let mut firsts = Vec::with_capacity(shares.len());
        let mut sorted: Vec<(u64, &[u8], u32)> = Vec::new();
        for (texts, _) in &shares {
            firsts.push(sorted.len());
            for &(_, text) in texts {
                let mut start = [0; 8];
                let length = text.len().min(8);
                start[..length].copy_from_slice(&text[..length]);
                sorted.push((u64::from_be_bytes(start), text, sorted.len() as u32));
            }
        }
        sort_entries(&mut sorted, threads)?;
        let nulls = distinct
            .iter()
            .flat_map(|distinct| &distinct.ids)
            .flatten()
            .any(|&id| id == NULL);
        let count = sorted.len() as u32;
        let nulls_first = nulls && modifiers.nulls == NullOrder::NullsFirst;
        let mut numbers = vec![0u32; sorted.len()];
        for (number, &(_, _, at)) in (0..).zip(&sorted) {
            let number = if modifiers.order == OrderType::Descending {
                count - 1 - number
            } else {
                number
            };
            numbers[at as usize] = number + u32::from(nulls_first);
        }
        let null = if nulls_first { 0 } else { count };
        let by_range = workers::parts(threads, distinct.len(), |range| {
            let mut number_of = vec![0u32; distinct[range].texts.len()];
            for ((_, places), first) in shares.iter().zip(&firsts) {
                for &(id, place) in &places[range] {
                    number_of[id as usize] = numbers[first + place as usize];
                }
            }
            let number = |&id: &u32| if id == NULL { null } else { number_of[id as usize] };
            let chunks = distinct[range].ids.iter();
            Ok(chunks
                .map(|ids| ids.iter().map(number).collect())
                .collect::<Vec<Vec<u32>>>())
        })?;
        let last = (count + u32::from(nulls)).saturating_sub(1);
        Ok(Some(Self {
            numbers: by_range.into_iter().flatten().collect(),
            bits: u32::BITS - last.leading_zeros(),
            shift,
        }))
    }

    fn add<W: Word>(&self, chunk: usize, entries: &mut [W]) {
        if self.bits == 0 {
            return;
        }
        for (entry, &number) in entries.iter_mut().zip(&self.numbers[chunk]) {
            *entry = entry.with(u128::from(number), self.shift);
        }
    }
}

/// What is known of a column from its values.
enum Found {
    Integers(Vector, Values),
    Texts(UnifiedFormat, Option<Texts>),
}

impl Found {
    fn texts(&self) -> &UnifiedFormat {
        match self {
            Self::Texts(column, _) => column,
            Self::Integers(..) => unreachable!("a column of texts"),
        }
    }
}

/// How the values of a column become numbers, of any kind.
enum ColumnCodes {
    Integers(Codes),
    Texts(TextCodes),
    Ranks(Ranks),
}

/// How the values of a column become numbers from 0 on that order as they do.
#[derive(Clone, Copy)]
struct Codes {
    /// the value whose number is the least
    first: i128,
    descending: bool,
    /// what is added to the numbers of values: 1 where NULL has 0
    base: u128,
    null: u128,
    bits: u32,
    shift: u32,
}

impl Codes {
    /// `None` where the values are too far from each other.
    fn new(values: Values, modifiers: OrderModifiers) -> Option<Self> {
        let (least, greatest) = values.bounds.unwrap_or((0, 0));
        let range = greatest.checked_sub(least)? as u128;
        let last = range + u128::from(values.nulls);
        let nulls_first = values.nulls && modifiers.nulls == NullOrder::NullsFirst;
        let descending = modifiers.order == OrderType::Descending;
        Some(Self {
            first: if descending { greatest } else { least },
            descending,
            base: u128::from(nulls_first),
            null: if nulls_first { 0 } else { last },
            bits: u128::BITS - last.leading_zeros(),
            shift: 0,
        })
    }

    /// Adds the numbers of the first rows of `column` to `entries`.
    fn add<W: Word>(&self, column: &Vector, entries: &mut [W]) {
        if self.bits == 0 {
            return;
        }
        let &Self {
            first,
            descending,
            base,
            null,
            shift,
            ..
        } = self;
        let validity = column.validity();
        with_integer!(column, T => {
            let data = &column.data::<T>()[..entries.len()];
            let code = |value: T| {
                // `T` is `i128` itself for some columns
                #[allow(clippy::unnecessary_cast)]
                let value = value as i128;
                (if descending { first - value } else { value - first }) as u128 + base
            };
            if validity.all_valid() {
                for (entry, &value) in entries.iter_mut().zip(data) {
                    *entry = entry.with(code(value), shift);
                }
            } else {
                for (row, (entry, &value)) in entries.iter_mut().zip(data).enumerate() {
                    *entry = entry.with(if validity.is_valid(row) { code(value) } else { null }, shift);
                }
            }
        });
    }
}

/// The rows of `window` in order, if its partitions and orders are such columns.
pub(super) fn sorted(
    window: &BoundWindow,
    chunks: &[DataChunk],
    count: usize,
    threads: usize,
) -> Result<Option<Sorted>> {
    let partitions = (window.partitions.iter()).map(|partition| (partition, OrderModifiers::ASC_NULLS_LAST));
    let orders = window.orders.iter().map(|(order, modifiers)| (order, *modifiers));
    let mut columns = Vec::new();
    for (key, modifiers) in partitions.chain(orders) {
        let &BoundExprKind::Reference(column) = &key.kind else {
            return Ok(None);
        };
        let text = key.return_type.id() == LogicalTypeId::Varchar;
        // an `i128` has all values of these but those of a UHUGEINT
        let integer = ordered_as_stored(&key.return_type) && key.return_type.physical_type() != PhysicalType::UInt128;
        if !text && !integer {
            return Ok(None);
        }
        columns.push((column, text, modifiers));
    }
    let found = per_chunk(chunks, threads, |chunk| {
        let read = columns.iter().map(|&(column, text, _)| {
            let count = chunk.len();
            if text {
                let column = chunk.column(column).to_unified(count);
                let texts = Texts::of(&column, count);
                return Found::Texts(column, texts);
            }
            let mut column = chunk.column(column).clone();
            column.flatten(count);
            let values = Values::of(&column, count);
            Found::Integers(column, values)
        });
        Ok((chunk.len(), read.collect::<Vec<Found>>()))
    })?;
    // the row takes the last bits, the last order those before it, and the first partition the first ones
    let row_bits = usize::BITS - (count - 1).leading_zeros();
    let mut taken = row_bits;
    let mut order_bits = row_bits;
    let mut codes = Vec::with_capacity(columns.len());
    for (at, &(_, text, modifiers)) in columns.iter().enumerate().rev() {
        let column = if text {
            let texts = found
                .iter()
                .try_fold(Texts::none(), |texts, (_, read)| match &read[at] {
                    Found::Texts(_, others) => others.as_ref().map(|others| texts.and(others)),
                    Found::Integers(..) => unreachable!("a column of texts"),
                });
            let by_bytes = match texts {
                Some(texts) if texts.places().count() <= Texts::PLACES => {
                    let places: Vec<usize> = texts.places().collect();
                    let seen = seen_at(&found, at, &places, threads)?;
                    Some(TextCodes::new(&places, &seen, texts.nulls, modifiers, taken))
                        .filter(|codes| codes.bits <= TextCodes::BITS)
                }
                _ => None,
            };
            if let Some(column) = by_bytes {
                taken += column.bits;
                ColumnCodes::Texts(column)
            } else {
                // the rows of an order by texts that are nearly all different are sorted by these once, not twice
                let few = at >= window.partitions.len();
                let Some(column) = Ranks::new(&found, at, modifiers, taken, few, threads)? else {
                    return Ok(None);
                };
                taken += column.bits;
                ColumnCodes::Ranks(column)
            }
        } else {
            let values = found
                .iter()
                .fold(Values::default(), |values, (_, read)| match &read[at] {
                    Found::Integers(_, others) => values.and(*others),
                    Found::Texts(..) => unreachable!("a column of integers"),
                });
            let Some(column) = Codes::new(values, modifiers) else {
                return Ok(None);
            };
            let column = Codes { shift: taken, ..column };
            taken += column.bits;
            ColumnCodes::Integers(column)
        };
        codes.push(column);
        if taken > u128::BITS {
            return Ok(None);
        }
        if at >= window.partitions.len() {
            order_bits = taken;
        }
    }
    codes.reverse();
    let bits = Bits {
        row: row_bits,
        order: order_bits,
    };
    if taken <= u64::BITS {
        sort::<u64>(&found, &codes, bits, count, threads).map(Some)
    } else {
        sort::<u128>(&found, &codes, bits, count, threads).map(Some)
    }
}

/// For each of `places`, whether a text of the column `at` has each of the things of [`byte_at`] there.
fn seen_at(
    found: &[(usize, Vec<Found>)],
    at: usize,
    places: &[usize],
    threads: usize,
) -> Result<Vec<[bool; BYTES_AT]>> {
    let share = found.len().div_ceil(threads * 4).max(1);
    let shares: Vec<_> = found.chunks(share).collect();
    let parts = workers::parts(threads, shares.len(), |part| {
        let mut seen = vec![[false; BYTES_AT]; places.len()];
        for (count, read) in shares[part] {
            crate::execution::interrupt::check()?;
            let column = read[at].texts();
            for row in (0..*count).filter(|&row| column.validity.is_valid(column.sel.get(row))) {
                let text = column.str_at(row);
                for (seen, &place) in seen.iter_mut().zip(places) {
                    seen[byte_at(text, place)] = true;
                }
            }
        }
        Ok(seen)
    })?;
    let mut all = vec![[false; BYTES_AT]; places.len()];
    for part in &parts {
        for (all, seen) in all.iter_mut().flatten().zip(part.iter().flatten()) {
            *all |= seen;
        }
    }
    Ok(all)
}

/// Which of the last bits of a number are of the row, and which of that or the orders.
#[derive(Clone, Copy)]
struct Bits {
    row: u32,
    order: u32,
}

fn sort<W: Word>(
    found: &[(usize, Vec<Found>)],
    codes: &[ColumnCodes],
    bits: Bits,
    count: usize,
    threads: usize,
) -> Result<Sorted> {
    let mut entries = vec![W::default(); count];
    let mut rest = entries.as_mut_slice();
    let mut tasks = Vec::new();
    let mut first = 0;
    let share = found.len().div_ceil(threads * 4).max(1);
    for (part, chunks) in found.chunks(share).enumerate() {
        let mut places;
        let len = chunks.iter().map(|(len, _)| len).sum();
        (places, rest) = rest.split_at_mut(len);
        let mut row = first;
        first += len;
        tasks.push(move || {
            for (at, (len, columns)) in chunks.iter().enumerate() {
                crate::execution::interrupt::check()?;
                let entries;
                (entries, places) = std::mem::take(&mut places).split_at_mut(*len);
                for entry in entries.iter_mut() {
                    *entry = W::of(row as u128);
                    row += 1;
                }
                for column in columns.iter().zip(codes) {
                    match column {
                        (Found::Integers(column, _), ColumnCodes::Integers(codes)) => codes.add(column, entries),
                        (Found::Texts(column, _), ColumnCodes::Texts(codes)) => codes.add(column, entries),
                        (_, ColumnCodes::Ranks(ranks)) => ranks.add(part * share + at, entries),
                        _ => unreachable!("the numbers of a column are of its kind"),
                    }
                }
            }
            Ok(())
        });
    }
    workers::each(tasks)?;
    let in_order = sort_entries(&mut entries, threads)?;
    let row_mask = !(u128::MAX.checked_shl(bits.row).unwrap_or(0));
    let rows = written(count, threads, |range, rows: &mut [usize]| {
        for (row, entry) in rows.iter_mut().zip(&entries[range]) {
            *row = (entry.bits() & row_mask) as usize;
        }
        Ok(())
    })?;
    // two rows are of one partition, or are peers, where their numbers differ in later bits alone
    let key = |at: usize, last: u32| entries[at].bits().checked_shr(last).unwrap_or(0);
    let parts = parts_of(
        count,
        threads,
        |at| key(at, bits.order) == key(at - 1, bits.order),
        |a, b| key(a, bits.row).cmp(&key(b, bits.row)),
    )?;
    Ok(Sorted {
        rows,
        in_order,
        backwards: false,
        order_keys: SortKeys::default(),
        parts,
    })
}
