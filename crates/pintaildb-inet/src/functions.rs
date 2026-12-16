// Ported from pintaildb-inet src/inet_functions.cpp (`INetFunctions`) @ fe7f60b
//
//! The casts of INET to and from VARCHAR and its functions, on the typed vectors of the struct's three fields.
//!
//! The address is stored as a signed HUGEINT, as the extension's first version stored it; the functions work on it
//! unsigned. An IPv6 address is stored with its top bit flipped, so that the signed order of the field is the order
//! of the addresses; an IPv4 one as it is.

use crate::ipaddress::{IP_ADDRESS_V4, IP_ADDRESS_V6, IPV4_DEFAULT_MASK, IPV6_DEFAULT_MASK, IpAddress};
use pintaildb_common::types::{ExtensionTypeText, LogicalType};
use pintaildb_common::vector::{DataChunk, UnifiedFormat, Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result};

const TOP_BIT: u128 = 1 << 127;

/// `FromCompatAddr`: the address of the stored field.
fn from_compat(stored: i128, ip_type: u8) -> u128 {
    let address = stored as u128;
    if ip_type == IP_ADDRESS_V6 {
        address ^ TOP_BIT
    } else {
        address
    }
}

/// `ToCompatAddr`: the stored field of an address.
fn to_compat(address: u128, ip_type: u8) -> i128 {
    (if ip_type == IP_ADDRESS_V6 {
        address ^ TOP_BIT
    } else {
        address
    }) as i128
}

/// The rows of an INET vector (`StructTypeTernary<uint8_t, hugeint_t, uint16_t>`): its validity and its three
/// fields, each in its unified format.
pub(crate) struct InetRows {
    rows: UnifiedFormat,
    fields: [UnifiedFormat; 3],
}

impl InetRows {
    pub(crate) fn new(source: &Vector, count: usize) -> Self {
        let mut flat = source.clone();
        flat.flatten(count);
        let children = flat.struct_children();
        Self {
            rows: flat.to_unified(count),
            fields: [0, 1, 2].map(|field| children[field].to_unified(count)),
        }
    }

    /// Row `row`, or `None` for NULL.
    pub(crate) fn get(&self, row: usize) -> Option<IpAddress> {
        if !self.rows.is_valid(row) {
            return None;
        }
        let at = |field: usize| self.fields[field].sel.get(row);
        let ip_type = self.fields[0].data::<u8>()[at(0)];
        Some(IpAddress {
            ip_type,
            address: from_compat(self.fields[1].data::<i128>()[at(1)], ip_type),
            mask: self.fields[2].data::<u16>()[at(2)],
        })
    }
}

/// Writes rows `0..count` of `result`, an INET vector, from `produce` (`None`: NULL).
pub(crate) fn write_inets(
    result: &mut Vector,
    count: usize,
    mut produce: impl FnMut(usize) -> Result<Option<IpAddress>>,
) -> Result<()> {
    result.prepare_flat(count.max(1));
    let mut nulls = Vec::new();
    {
        let children = result.struct_children_mut();
        let [types, addresses, masks] = children else {
            return Err(Error::new(ErrorKind::Internal, "an INET has three fields"));
        };
        let (types, addresses, masks) = (
            types.data_mut::<u8>(),
            addresses.data_mut::<i128>(),
            masks.data_mut::<u16>(),
        );
        for row in 0..count {
            match produce(row)? {
                Some(inet) => {
                    types[row] = inet.ip_type;
                    addresses[row] = to_compat(inet.address, inet.ip_type);
                    masks[row] = inet.mask;
                }
                None => nulls.push(row),
            }
        }
    }
    for row in nulls {
        result.set_null(row, true);
    }
    Ok(())
}

/// The text casts of INET.
pub(crate) struct InetText;

impl ExtensionTypeText for InetText {
    /// `CastINETToVarchar`.
    fn cast_to_varchar(&self, source: &Vector, result: &mut Vector, count: usize) -> Result<()> {
        let rows = InetRows::new(source, count);
        result.prepare_flat(count.max(1));
        result.write_strs(count, |row, out| match rows.get(row) {
            Some(inet) => {
                inet.write_text(out);
                true
            }
            None => false,
        });
        Ok(())
    }

    /// `CastVarcharToINET`: with TRY_CAST, NULL where a string is no address; else the error of the first.
    fn cast_from_varchar(&self, source: &Vector, result: &mut Vector, count: usize, try_cast: bool) -> Result<()> {
        let constant = source.vector_type() == VectorType::Constant;
        let rows = if constant { 1 } else { count };
        let strings = source.to_unified(rows);
        write_inets(result, rows, |row| {
            if !strings.is_valid(row) {
                return Ok(None);
            }
            match IpAddress::parse(strings.str_at(row)) {
                Ok(inet) => Ok(Some(inet)),
                Err(_) if try_cast => Ok(None),
                Err(message) => Err(Error::new(ErrorKind::Conversion, message)),
            }
        })?;
        if constant {
            result.set_constant();
        }
        Ok(())
    }
}

/// `INetFunctions::Host`: the address alone, without its mask.
pub(crate) fn host(arguments: &DataChunk, result: &mut Vector) -> Result<()> {
    let count = arguments.len();
    let rows = InetRows::new(arguments.column(0), count);
    result.prepare_flat(count.max(1));
    result.write_strs(count, |row, out| match rows.get(row) {
        Some(inet) => {
            let mask = if inet.ip_type == IP_ADDRESS_V4 {
                IPV4_DEFAULT_MASK
            } else {
                IPV6_DEFAULT_MASK
            };
            IpAddress { mask, ..inet }.write_text(out);
            true
        }
        None => false,
    });
    Ok(())
}

/// `INetFunctions::Family`: 4 or 6.
pub(crate) fn family(arguments: &DataChunk, result: &mut Vector) -> Result<()> {
    let count = arguments.len();
    let rows = InetRows::new(arguments.column(0), count);
    result.prepare_flat(count.max(1));
    let mut nulls = Vec::new();
    let data = result.data_mut::<u8>();
    for (row, slot) in data[..count].iter_mut().enumerate() {
        match rows.get(row) {
            Some(inet) => *slot = if inet.ip_type == IP_ADDRESS_V4 { 4 } else { 6 },
            None => nulls.push(row),
        }
    }
    for row in nulls {
        result.set_null(row, true);
    }
    Ok(())
}

/// An INET to INET function, row by row.
fn map_inet(arguments: &DataChunk, result: &mut Vector, op: fn(&IpAddress) -> IpAddress) -> Result<()> {
    let count = arguments.len();
    let rows = InetRows::new(arguments.column(0), count);
    write_inets(result, count, |row| Ok(rows.get(row).map(|inet| op(&inet))))
}

/// `INetFunctions::Netmask`.
pub(crate) fn netmask(arguments: &DataChunk, result: &mut Vector) -> Result<()> {
    map_inet(arguments, result, IpAddress::netmask)
}

/// `INetFunctions::Network`.
pub(crate) fn network(arguments: &DataChunk, result: &mut Vector) -> Result<()> {
    map_inet(arguments, result, IpAddress::network)
}

/// `INetFunctions::Broadcast`.
pub(crate) fn broadcast(arguments: &DataChunk, result: &mut Vector) -> Result<()> {
    map_inet(arguments, result, IpAddress::broadcast)
}

fn out_of_range(message: String) -> Error {
    Error::new(ErrorKind::OutOfRange, message)
}

/// `AddImplementation`: the address `value` further on (or back, when negative). The unsigned address overflows
/// as `AddOperatorOverflowCheck` / `SubtractOperatorOverflowCheck` say, and an IPv4 one may not reach
/// 255.255.255.255.
fn add(inet: IpAddress, value: i128) -> Result<IpAddress> {
    if value == 0 {
        return Ok(inet);
    }
    let address = if value > 0 {
        let amount = value as u128;
        inet.address.checked_add(amount).ok_or_else(|| {
            out_of_range(format!(
                "Overflow in addition of UINT128 ({} + {amount})!",
                inet.address
            ))
        })?
    } else {
        // the negation of the smallest HUGEINT is itself, as in the extension
        let amount = value.wrapping_neg() as u128;
        inet.address.checked_sub(amount).ok_or_else(|| {
            out_of_range(format!(
                "Overflow in subtraction of UINT128 ({} - {amount})!",
                inet.address
            ))
        })?
    };
    if inet.ip_type == IP_ADDRESS_V4 && address >= 0xffff_ffff {
        let mut text = Vec::new();
        inet.write_text(&mut text);
        return Err(out_of_range(format!(
            "Cannot add {value} to {}.",
            String::from_utf8_lossy(&text)
        )));
    }
    Ok(IpAddress { address, ..inet })
}

/// `INET + HUGEINT` and `INET - HUGEINT` (`negate`).
fn add_rows(arguments: &DataChunk, result: &mut Vector, negate: bool) -> Result<()> {
    let count = arguments.len();
    let rows = InetRows::new(arguments.column(0), count);
    let values = arguments.column(1).to_unified(count);
    let data = values.data::<i128>();
    write_inets(result, count, |row| {
        let Some(inet) = rows.get(row) else { return Ok(None) };
        if !values.is_valid(row) {
            return Ok(None);
        }
        let value = data[values.sel.get(row)];
        add(inet, if negate { value.wrapping_neg() } else { value }).map(Some)
    })
}

/// `INetFunctions::Add`.
pub(crate) fn add_function(arguments: &DataChunk, result: &mut Vector) -> Result<()> {
    add_rows(arguments, result, false)
}

/// `INetFunctions::Subtract`.
pub(crate) fn subtract_function(arguments: &DataChunk, result: &mut Vector) -> Result<()> {
    add_rows(arguments, result, true)
}

/// `ContainsImplementation`: whether the network of `left` lies within that of `right`, of the same family.
fn contains(left: &IpAddress, right: &IpAddress) -> bool {
    left.ip_type == right.ip_type
        && left.network().address >= right.network().address
        && left.broadcast().address <= right.broadcast().address
}

/// `<<=` (`ContainsLeft`), or with `swap` `>>=` (`ContainsRight`).
fn contains_rows(arguments: &DataChunk, result: &mut Vector, swap: bool) -> Result<()> {
    let count = arguments.len();
    let left = InetRows::new(arguments.column(0), count);
    let right = InetRows::new(arguments.column(1), count);
    result.prepare_flat(count.max(1));
    let mut nulls = Vec::new();
    let data = result.data_mut::<bool>();
    for (row, slot) in data[..count].iter_mut().enumerate() {
        match (left.get(row), right.get(row)) {
            (Some(l), Some(r)) => *slot = if swap { contains(&r, &l) } else { contains(&l, &r) },
            _ => nulls.push(row),
        }
    }
    for row in nulls {
        result.set_null(row, true);
    }
    Ok(())
}

/// `INetFunctions::ContainsLeft`.
pub(crate) fn contains_left(arguments: &DataChunk, result: &mut Vector) -> Result<()> {
    contains_rows(arguments, result, false)
}

/// `INetFunctions::ContainsRight`.
pub(crate) fn contains_right(arguments: &DataChunk, result: &mut Vector) -> Result<()> {
    contains_rows(arguments, result, true)
}

/// The INET type: `STRUCT(ip_type UTINYINT, address HUGEINT, mask USMALLINT)` named INET. The address would be a
/// UHUGEINT, but the extension's first version made it a HUGEINT, which databases it wrote keep.
pub fn inet_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("ip_type".to_string(), LogicalType::UTINYINT),
        ("address".to_string(), LogicalType::HUGEINT),
        ("mask".to_string(), LogicalType::USMALLINT),
    ])
    .with_alias("INET")
}
