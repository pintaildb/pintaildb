//! The module a web page loads. JavaScript (`js/engine.js`) writes a request as JSON to the file [`REQUEST`] of the file
//! system it gives the module, calls [`pintaildb_call`], and reads the answer from [`RESPONSE`]. As both sides only see
//! files, no pointer crosses the boundary.
//!
//! Requests: `{"op": "open", "path"?}`, `{"op": "connect"}`, `{"op": "disconnect", "connection"}`,
//! `{"op": "query", "connection", "sql", "parameters"?, "format": "rows" | "arrow"}` and `{"op": "close"}`.

mod answer;
mod parameters;

use std::cell::RefCell;
use std::collections::HashMap;

use pintaildb::{Connection, Database, Error, ErrorKind, QueryResult, Result};
use serde_json::{Value as Json, json};

const REQUEST: &str = "/.pintaildb/request";
const RESPONSE: &str = "/.pintaildb/response";

/// What a database may use of the 4 GiB a module can have at most. A module that asks for more memory than there is ends,
/// while a query over the limit is an error.
const MEMORY_LIMIT: &str = "2GB";

/// How deep an expression may nest: a worker's stack was full at 460.
const EXPRESSION_DEPTH: usize = 250;

/// The rows in one record batch of an Arrow answer.
const BATCH_ROWS: usize = 65_536;

#[derive(Default)]
struct Session {
    database: Option<Database>,
    connections: HashMap<u64, Connection>,
    last_connection: u64,
}

thread_local! {
    static SESSION: RefCell<Session> = RefCell::default();
}

/// Answers the request in [`REQUEST`]: 0 with the answer in [`RESPONSE`], 1 with an error there, 2 when the files could
/// not be used.
// SAFETY: no other function of the module has this name
#[unsafe(no_mangle)]
pub extern "C" fn pintaildb_call() -> i32 {
    let Ok(request) = std::fs::read(REQUEST) else {
        return 2;
    };
    let (status, bytes) = match SESSION.with_borrow_mut(|session| session.answer(&request)) {
        Ok(bytes) => (0, bytes),
        Err(error) => (1, error_json(&error)),
    };
    if std::fs::write(RESPONSE, bytes).is_err() {
        return 2;
    }
    status
}

/// Sees to it that a large block of memory is free before a query. The allocator asks the browser for more in steps of
/// 64 KiB, and each step takes up to a millisecond: a query that needed 600 MB more spent seconds on them. It keeps what is
/// given back, so a block that is reserved and freed at once gets the memory in one step. Memory that nothing was written to
/// takes up no room in the machine. Where the browser refuses, a smaller block has to do, or none.
#[cfg(target_family = "wasm")]
fn free_memory_ahead() {
    for megabytes in [1024, 512, 256, 128, 64] {
        let mut block = Vec::<u8>::new();
        if block.try_reserve_exact(megabytes << 20).is_ok() {
            // without this the compiler may leave out a block that nothing uses
            std::hint::black_box(&mut block);
            return;
        }
    }
}

#[cfg(not(target_family = "wasm"))]
fn free_memory_ahead() {}

fn error_json(error: &Error) -> Vec<u8> {
    json!({ "message": error.to_string() }).to_string().into_bytes()
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message.into())
}

impl Session {
    fn answer(&mut self, request: &[u8]) -> Result<Vec<u8>> {
        let request: Json =
            serde_json::from_slice(request).map_err(|error| invalid(format!("the request is no JSON: {error}")))?;
        match request["op"].as_str() {
            Some("open") => self.open(request["path"].as_str()),
            Some("connect") => self.connect(),
            Some("disconnect") => {
                self.connections.remove(&connection_id(&request)?);
                Ok(b"{}".to_vec())
            }
            Some("query") => {
                free_memory_ahead();
                self.query(&request)
            }
            Some("close") => {
                self.connections.clear();
                self.database = None;
                Ok(b"{}".to_vec())
            }
            _ => Err(invalid(format!("unknown request {}", request["op"]))),
        }
    }

    fn open(&mut self, path: Option<&str>) -> Result<Vec<u8>> {
        if self.database.is_some() {
            return Err(invalid("the module has a database open already"));
        }
        let database = match path {
            Some(path) => Database::open(path, false)?,
            None => Database::open_in_memory()?,
        };
        let mut connection = database.connect()?;
        connection.query(&format!("SET GLOBAL memory_limit = '{MEMORY_LIMIT}'"))?;
        // temporary files would be in the same memory
        connection.query("SET GLOBAL temp_directory = ''")?;
        // what goes over an expression after it was parsed takes a level of the stack for each term of a + b + c
        connection.query(&format!("SET GLOBAL max_expression_depth = {EXPRESSION_DEPTH}"))?;
        let version = connection.query("SELECT version()")?.value(0, 0).try_to_string()?;
        self.database = Some(database);
        Ok(json!({ "version": version }).to_string().into_bytes())
    }

    fn connect(&mut self) -> Result<Vec<u8>> {
        let database = self.database.as_ref().ok_or_else(|| invalid("no database is open"))?;
        let connection = database.connect()?;
        self.last_connection += 1;
        self.connections.insert(self.last_connection, connection);
        Ok(json!({ "connection": self.last_connection }).to_string().into_bytes())
    }

    fn query(&mut self, request: &Json) -> Result<Vec<u8>> {
        let connection = self
            .connections
            .get_mut(&connection_id(request)?)
            .ok_or_else(|| invalid("the connection is closed"))?;
        let sql = request["sql"]
            .as_str()
            .ok_or_else(|| invalid("a query needs its SQL text"))?;
        let result = run(connection, sql, &request["parameters"])?;
        match request["format"].as_str() {
            Some("arrow") => arrow_stream(&result),
            _ => answer::rows(&result),
        }
    }
}

fn connection_id(request: &Json) -> Result<u64> {
    request["connection"]
        .as_u64()
        .ok_or_else(|| invalid("the request names no connection"))
}

/// Runs `sql`: any number of statements without parameters, one with them.
fn run(connection: &mut Connection, sql: &str, given: &Json) -> Result<QueryResult> {
    match given {
        Json::Array(values) if !values.is_empty() => {
            let values = values.iter().map(parameters::value).collect::<Result<Vec<_>>>()?;
            let statement = connection.prepare(sql)?;
            connection.execute(&statement, &values)
        }
        Json::Object(values) if !values.is_empty() => {
            let values = values
                .iter()
                .map(|(name, value)| Ok((name.clone(), parameters::value(value)?)))
                .collect::<Result<HashMap<_, _>>>()?;
            let statement = connection.prepare(sql)?;
            connection.execute_named(&statement, values)
        }
        _ => connection.query(sql),
    }
}

/// The result as an Arrow IPC stream, which `tableFromIPC` of the `apache-arrow` package reads.
fn arrow_stream(result: &QueryResult) -> Result<Vec<u8>> {
    let failed = |error: &dyn std::fmt::Display| Error::new(ErrorKind::Conversion, error.to_string());
    let batches = pintaildb::record_batches(result, BATCH_ROWS)?;
    let mut writer = arrow_ipc::writer::StreamWriter::try_new(Vec::new(), &pintaildb::arrow_schema(result))
        .map_err(|error| failed(&error))?;
    for batch in &batches {
        writer.write(batch).map_err(|error| failed(&error))?;
    }
    writer.into_inner().map_err(|error| failed(&error))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(session: &mut Session, request: &Json) -> Result<Json> {
        let bytes = session.answer(request.to_string().as_bytes())?;
        Ok(serde_json::from_slice(&bytes).unwrap())
    }

    fn session() -> Session {
        let mut session = Session::default();
        ask(&mut session, &json!({"op": "open"})).unwrap();
        ask(&mut session, &json!({"op": "connect"})).unwrap();
        session
    }

    fn query(session: &mut Session, sql: &str, parameters: &Json) -> Result<Json> {
        ask(
            session,
            &json!({"op": "query", "connection": 1, "sql": sql, "parameters": parameters}),
        )
    }

    #[test]
    fn answers_have_columns_and_their_values() {
        let mut session = session();
        let answer = query(
            &mut session,
            "SELECT 42 AS a, 9007199254740993 AS b, 'x\"y' AS c, NULL AS d, 1.50 AS e, 'nan'::DOUBLE AS f, \
             '\\xAB\\x01'::BLOB AS g, DATE '2026-12-28' AS h",
            &Json::Null,
        )
        .unwrap();
        assert_eq!(answer["rows"], 1);
        assert_eq!(answer["names"], json!(["a", "b", "c", "d", "e", "f", "g", "h"]));
        assert_eq!(
            answer["columns"],
            json!([
                [42],
                ["9007199254740993"],
                ["x\"y"],
                [null],
                ["1.50"],
                ["NaN"],
                ["ab01"],
                ["2026-12-28"]
            ])
        );
        assert_eq!(answer["kinds"][1], "bigint");
        assert_eq!(answer["kinds"][5], "number");
        assert_eq!(answer["kinds"][6], "bytes");
    }

    #[test]
    fn nested_values_keep_their_shape() {
        let mut session = session();
        let answer = query(
            &mut session,
            "SELECT [1, NULL, 3] AS a, {'x': 1::BIGINT, 'y': ['b']} AS b, MAP {'k': 2} AS c",
            &Json::Null,
        )
        .unwrap();
        assert_eq!(answer["columns"], json!([[[1, null, 3]], [["1", ["b"]]], [[["k", 2]]]]));
        assert_eq!(
            answer["kinds"],
            json!([
                {"list": "number"},
                {"struct": [["x", "bigint"], ["y", {"list": "text"}]]},
                {"map": ["text", "number"]}
            ])
        );
    }

    #[test]
    fn parameters_by_position_and_by_name() {
        let mut session = session();
        let given = json!([1, 2.5, "t", null, true, {"bigint": "9007199254740993"}, {"bytes": "ab01"}, {"date": 0}]);
        let answer = query(&mut session, "SELECT ?, ?, ?, ?, ?, ?, ?, ?", &given).unwrap();
        assert_eq!(
            answer["columns"],
            json!([
                [1],
                [2.5],
                ["t"],
                [null],
                [true],
                ["9007199254740993"],
                ["ab01"],
                ["1970-01-01 00:00:00"]
            ])
        );
        let answer = query(&mut session, "SELECT $a + $b AS c", &json!({"a": 1, "b": 2})).unwrap();
        assert_eq!(answer["columns"][0][0].to_string().replace('"', ""), "3");
    }

    #[test]
    fn errors_leave_the_session_usable() {
        let mut session = session();
        let error = query(&mut session, "SELECT nothing", &Json::Null).unwrap_err();
        assert!(error.to_string().starts_with("Binder Error"), "{error}");
        assert!(
            ask(
                &mut session,
                &json!({"op": "query", "connection": 7, "sql": "SELECT 1"})
            )
            .is_err()
        );
        assert!(query(&mut session, "SELECT 1", &Json::Null).is_ok());
        ask(&mut session, &json!({"op": "close"})).unwrap();
        assert!(query(&mut session, "SELECT 1", &Json::Null).is_err());
    }

    #[test]
    fn arrow_answers_are_ipc_streams() {
        let mut session = session();
        let request = json!({"op": "query", "connection": 1, "sql": "SELECT range AS a FROM range(100000)",
            "format": "arrow"});
        let bytes = session.answer(request.to_string().as_bytes()).unwrap();
        let reader = arrow_ipc::reader::StreamReader::try_new(bytes.as_slice(), None).unwrap();
        assert_eq!(reader.map(|batch| batch.unwrap().num_rows()).sum::<usize>(), 100_000);
    }
}
