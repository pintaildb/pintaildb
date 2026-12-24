use pintaildb_common::serializer::{BinaryDeserializer, BinarySerializer, SerializationOptions};
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::variant::VariantNode;

#[test]
fn an_aggregate_state_type_keeps_its_function() {
    let layout = LogicalType::struct_type(vec![("count".into(), LogicalType::UBIGINT)]);
    let ty = LogicalType::aggregate_state_of(
        &layout,
        "stddev_samp",
        0,
        vec![LogicalType::BIGINT],
        LogicalType::DOUBLE,
    );
    let bytes = BinarySerializer::serialize(&ty, SerializationOptions::default());
    let back: LogicalType = BinaryDeserializer::deserialize(&bytes).unwrap();
    assert!(back.is_aggregate_state(), "{back:?}");
    assert_eq!(back.aggregate_state_info().unwrap().0, "stddev_samp");
    assert_eq!(back, ty);
}

/// Versions up to 0.2.1 wrote ANY for the argument of these states; the type is read from the values they hold.
#[test]
fn an_argument_of_any_type_is_read_as_the_type_of_the_values() {
    let one = LogicalType::struct_type(vec![("value".into(), LogicalType::DATE)]);
    let any = LogicalType::new(LogicalTypeId::Any);
    for (function, layout, expected) in [
        ("list", LogicalType::list(LogicalType::BIGINT), LogicalType::BIGINT),
        ("min", LogicalType::VARCHAR, LogicalType::VARCHAR),
        ("first", one, LogicalType::DATE),
        ("count", LogicalType::BIGINT, any.clone()),
    ] {
        let ty = LogicalType::aggregate_state_of(&layout, function, 0, vec![any.clone()], LogicalType::SQLNULL);
        let bytes = BinarySerializer::serialize(&ty, SerializationOptions::default());
        let back: LogicalType = BinaryDeserializer::deserialize(&bytes).unwrap();
        let (_, _, arguments, _) = back.aggregate_state_info().unwrap();
        assert_eq!(arguments, [expected], "{function}");
    }
}

/// The type of `string_agg(VARCHAR, '-') EXPORT_STATE` in a file of the C++ baseline: a TYPE is the type, and a
/// VARIANT the STRUCT that holds it.
const STATE_OF_CPP: &str = "\
     64001965000164000165000f4147475245474154455f535441544567000165000200000a706172616d65746572730100640064006565\
     0001640004c800640064650001640005c80002000004747970650100640006ffffffff00000576616c7565010064006d650001640005\
     c800040000046b6579730100640065650001640004c800640019ffffffffffffffff0000086368696c6472656e010064006565000164\
     0004c800640064650001640005c8000200000a6b6579735f696e646578010064001effffffff00000c76616c7565735f696e64657801\
     0064001effffffffffffffffffffffffffff00000676616c7565730100640065650001640004c800640064650001640005c800020000\
     07747970655f6964010064001cffffffff00000b627974655f6f6666736574010064001effffffffffffffffffffffffffff00000464\
     617461010064001affffffffffffffffffffffffffffffffffff650000660064000265000066006400026500006600640019ffffffff\
     650001ffffffffffff65000066006400026500006600640019ffffffff65000066006400046500006600640000ffffffff6500006600\
     640000ffffffff65000066006400016500006600640002650000660010ffff650000660000ffffffffffffffffffff6500006600055c\
     7830312dffffffffffffffffffffffffffffffff00000d66756e6374696f6e5f6e616d6501006400640019ffff65000066000a737472\
     696e675f616767ffffffffffffffffffff";

/// The same in a file of version 0.1.5: a TYPE and a VARIANT are bytes.
const STATE_OF_0_1_5: &str = "\
     64001965000164000165000f4147475245474154455f535441544567000165000200000d66756e6374696f6e5f6e616d650100640064\
     0019ffff65000066000a737472696e675f616767ffffffff00000a706172616d657465727301006400640065650001640004c8006400\
     64650001640005c80002000004747970650100640006ffffffff00000576616c7565010064006d650001640005c800040000046b6579\
     730100640065650001640004c800640019ffffffffffffffff0000086368696c6472656e0100640065650001640004c8006400646500\
     01640005c8000200000a6b6579735f696e646578010064001effffffff00000c76616c7565735f696e646578010064001effffffffff\
     ffffffffffffffffff00000676616c7565730100640065650001640004c800640064650001640005c80002000007747970655f696401\
     0064001cffffffff00000b627974655f6f6666736574010064001effffffffffffffffffffffffffff00000464617461010064001aff\
     ffffffffffffffffffffffffffffffffff65000066006400026500006600640002650000660005640019ffffffff650001ffffffffff\
     ff6500006600640002650000660005640019ffffffff650000660007030d010000002dffffffffffffffffffffffffffffffffffff";

fn bytes_of(hex: &str) -> Vec<u8> {
    let digits = hex.as_bytes().chunks(2);
    digits
        .map(|two| u8::from_str_radix(std::str::from_utf8(two).unwrap(), 16).unwrap())
        .collect()
}

#[test]
fn states_of_the_baseline_and_of_older_files() {
    let cpp: LogicalType = BinaryDeserializer::deserialize(&bytes_of(STATE_OF_CPP)).unwrap();
    let older: LogicalType = BinaryDeserializer::deserialize(&bytes_of(STATE_OF_0_1_5)).unwrap();
    assert_eq!(cpp, older);
    for ty in [cpp, older] {
        let (function, _, arguments, _) = ty.aggregate_state_info().unwrap();
        assert_eq!(function, "string_agg");
        assert_eq!(arguments, [LogicalType::VARCHAR, LogicalType::VARCHAR]);
        assert_eq!(ty.aggregate_state_constants(), [None, Some(Value::varchar("-"))]);
        // written, it has the parts of the baseline's, whose properties come in no fixed order
        let mut written = BinarySerializer::serialize(&ty, SerializationOptions::default());
        let mut expected = bytes_of(STATE_OF_CPP);
        written.sort_unstable();
        expected.sort_unstable();
        assert_eq!(written, expected);
    }
}

#[test]
fn types_and_variants_as_values() {
    let list = LogicalType::list(LogicalType::DATE);
    let held = BinarySerializer::serialize(&list, SerializationOptions::default());
    let node = |value: &Value| VariantNode::from_value(value).unwrap().encode();
    let object = Value::struct_value(vec![
        ("a".into(), Value::bigint(5)),
        (
            "b".into(),
            Value::list(LogicalType::VARCHAR, vec![Value::varchar("x"), Value::varchar("y")]).unwrap(),
        ),
    ]);
    // (a text of 94 bytes makes a VARIANT of 100)
    let long = Value::varchar("x".repeat(94));
    for (id, bytes) in [
        (LogicalTypeId::Type, held),
        (LogicalTypeId::Variant, node(&object)),
        (LogicalTypeId::Variant, node(&long)),
        (LogicalTypeId::Variant, node(&Value::null(LogicalType::INTEGER))),
    ] {
        let value = Value::new(LogicalType::new(id), ValueData::Bytes(bytes.clone())).unwrap();
        let written = BinarySerializer::serialize(&value, SerializationOptions::default());
        assert_eq!(BinaryDeserializer::deserialize::<Value>(&written).unwrap(), value);
        // as versions up to 0.2.1 wrote it
        let ty = BinarySerializer::serialize(value.logical_type(), SerializationOptions::default());
        let older = [
            &[100, 0][..],
            &ty,
            &[101, 0, 0, 102, 0, bytes.len() as u8],
            &bytes,
            &[255, 255],
        ]
        .concat();
        assert!(bytes.len() < 128);
        assert_eq!(BinaryDeserializer::deserialize::<Value>(&older).unwrap(), value);
    }
}
