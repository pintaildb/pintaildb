//! The aggregates that keep the bits or the numbers of their rows in a state of a fixed size: `bit_xor` and its kin,
//! `bool_and`, `bool_or`, `corr`, `covar_pop`, the regressions, `skewness`, `kurtosis`, `product`, `fsum` and `favg`.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect()
}

const TABLE: &str = "CREATE TABLE t AS SELECT i, i % 5 AS few, i % 20000 AS many, CASE WHEN i % 7 = 0 THEN \
             NULL ELSE i * 0.37 END::DOUBLE AS x, CASE WHEN i % 11 = 0 THEN NULL ELSE (i * 7919 % \
             1009) * 0.13 END::DOUBLE AS y, CASE WHEN i % 13 <> 0 THEN i * 104729 - 5000000 END AS n \
             FROM range(100000) r(i)";

/// The results are those of the C++ baseline.
#[test]
fn results_are_those_of_the_baseline() {
    let db = Database::open_in_memory().unwrap();
    let c = &mut db.connect().unwrap();
    rows(c, TABLE);
    let cases: &[(&str, &[&str])] = &[
        (
            "SELECT few, bit_xor(n), bit_and(n), bit_or(n), bit_xor((n % 2000000000)::INTEGER), \
             bit_or((i % 200)::UTINYINT), bit_xor(n::HUGEINT * 99999999999999), bit_xor(i::UHUGEINT * \
             99999999999999), bool_and(n > -5000000), bool_or(n < 0) FROM t GROUP BY few ORDER BY few",
            &[
                "0,-6350931733,0,-1,-231414549,255,-891482686703173715452151,16376010740615708064,true,true",
                "1,-4693688971,0,-1,-264446603,255,-707780576820030659513681,15247061922663976000,true,true",
                "2,4683541689,0,-1,109702329,255,935079669527476862243999,13827256011089615456,true,true",
                "3,7899738316,0,-1,1971854540,255,937780690593867620960080,12476648979932734528,true,true",
                "4,12057870503,0,-1,72019111,255,343445305800424383952201,7056047486450972320,true,true",
            ],
        ),
        (
            "SELECT bit_xor(n), bit_and(i + 1024), bit_or(n), bit_xor(i::UBIGINT), bool_and(i >= 0), \
             bool_or(i < 0), bit_xor(n) FILTER (i < 0), bool_and(NULL::BOOLEAN) FROM t",
            &["10235042124,0,-1,0,true,false,NULL,NULL"],
        ),
        (
            "SELECT sum(a), sum(b), sum(c), count(*) FILTER (d), count(a) FROM (SELECT bit_xor(n) a, \
             bit_and(n) b, bit_or(n::SMALLINT) c, bool_and(n > 0) d FROM (SELECT many, CASE WHEN n % \
             30000 = n % 60000 THEN n % 30000 END AS n FROM t) GROUP BY many)",
            &["178653176,180011481,411466617,19718,19742"],
        ),
        (
            "SELECT few, round(corr(y, x), 12), round(covar_pop(y, x), 8), round(covar_samp(y, x), 8), \
             regr_count(y, x), round(regr_slope(y, x), 12), round(regr_intercept(y, x), 9), \
             round(regr_r2(y, x), 12) FROM t GROUP BY few ORDER BY few",
            &[
                "0,-0.000317222711,-128.28741056,-128.29564362,15583,-1.12471e-06,65.542398654,1.0063e-07",
                "1,0.000988659035,399.90386317,399.92952435,15585,3.505104e-06,65.442966433,9.77447e-07",
                "2,0.001594246308,644.82129704,644.86267418,15585,5.651772e-06,65.420634959,2.541621e-06",
                "3,0.000948683984,383.66871366,383.69333464,15584,3.363235e-06,65.451692225,9.00001e-07",
                "4,0.001398310268,565.49524434,565.53153125,15585,4.95649e-06,65.426841754,1.955272e-06",
            ],
        ),
        (
            "SELECT few, round(regr_avgx(y, x), 6), round(regr_avgy(y, x), 9), round(regr_sxx(y, x), \
             0), round(regr_syy(y, x), 4), round(regr_sxy(y, x), 2), round(skewness(y), 9), \
             round(kurtosis(y), 9), round(kurtosis_pop(y), 9), round(fsum(y), 6), round(favg(y), 9), \
             round(product(1 + y / 1e6), 9) FROM t GROUP BY few ORDER BY few",
            &[
                "0,18498.3187,65.521593403,1777437813560.0,22343297.0807,-1999102.72,0.000110095,-1.20005452,-1.200054513,1191302.06,65.524561905,3.291192628",
                "1,18500.69418,65.507813282,1778121993711.0,22349621.8277,6232501.71,-2.8075e-05,-1.200206082,-1.200206032,1191129.55,65.511470135,3.290624952",
                "2,18500.693231,65.525196663,1778121884080.0,22347039.272,10049539.91,-0.000150865,-1.200081916,-1.200081901,1191352.11,65.523710813,3.291357348",
                "3,18499.507157,65.513910421,1777780213508.0,22343409.5189,5979093.23,-0.000133466,-1.199988925,-1.199988935,1191312.33,65.521522935,3.291226434",
                "4,18500.693824,65.518540263,1778121788087.0,22341016.5335,8813243.38,-7.301e-06,-1.199920219,-1.199920248,1191272.55,65.519335057,3.291095521",
            ],
        ),
        (
            "SELECT count(c), count(k), sum(r), count(f), count(p), round(sum(c), 6), round(sum(k), \
             4), round(sum(f), 4) FROM (SELECT corr(y, x) c, kurtosis(y) k, regr_count(y, x) r, \
             fsum(y) f, product(y) p FROM t GROUP BY many)",
            &["20000,20000,77922,20000,20000,-13.683926,-13312.9195,5956368.6"],
        ),
        (
            "SELECT corr(y, x), regr_count(y, x), favg(y), product(1 + y / 1e6), skewness(x) FROM t WHERE x IS \
             NULL",
            &["NULL,0,65.53637637637638,2.342183758251279,NULL"],
        ),
        (
            "SELECT few, bit_xor(DISTINCT n % 1000), bit_and(DISTINCT i % 64 + 64), bool_or(DISTINCT n \
             > 0), bit_xor(n) FILTER (i % 3 = 0), bit_xor(h), bit_and(h), bit_or(u), bit_xor(u), \
             bit_xor(b), bit_and(b), bit_or(b) FROM (SELECT few, i, n, n::HUGEINT * -170141183460469 \
             AS h, 340282366920938463463374607431768211455::UHUGEINT - i::UHUGEINT AS u, (i * \
             3)::INTEGER::BIT AS b FROM t) GROUP BY few ORDER BY few",
            &[
                "0,-147,64,true,-10694246071,1346402136239464324584021,0,340282366920938463463374607431768211455,52288,00000000000001001000001011100000,00000000000000000000000000000000,00000000000001111111111111111111",
                "1,-411,64,true,-8406511421,2096830363903267581902843,0,340282366920938463463374607431768211455,72288,00000000000001110111000100000000,00000000000000000000000000000000,00000000000001111111111111111111",
                "2,5,64,true,-13628587270,1836357722932495558976915,0,340282366920938463463374607431768211455,91200,00000000000000001110111100100000,00000000000000000000000000000000,00000000000001111111111111111111",
                "3,990,64,true,-9917636554,-2404227676728425331677792,0,340282366920938463463374607431768211455,112288,00000000000000001101000100000000,00000000000000000000000000000000,00000000000001111111111111111111",
                "4,483,64,true,931257969,717310850339494474077245,0,340282366920938463463374607431768211455,66752,00000000000000000100001101100000,00000000000000000000000000000000,00000000000001111111111111111111",
            ],
        ),
        (
            "SELECT many % 3, bit_xor(CASE WHEN many % 3 = 1 THEN n END), bit_and(CASE WHEN many % 3 = \
             1 THEN h END), bool_and(CASE WHEN many % 3 = 1 THEN n > 0 END), bit_or(CASE WHEN many % 3 \
             = 1 THEN b END), round(corr(CASE WHEN many % 3 = 1 THEN y END, x), 9), regr_count(CASE \
             WHEN many % 3 = 1 THEN y END, x) FROM (SELECT *, n::HUGEINT * -5 AS h, (i * \
             3)::INTEGER::BIT AS b FROM t) GROUP BY 1 ORDER BY 1",
            &[
                "0,NULL,NULL,NULL,NULL,NULL,0",
                "1,-13442359707,0,false,00000000000001111111111111111111,0.005258253,25975",
                "2,NULL,NULL,NULL,NULL,NULL,0",
            ],
        ),
        (
            "SELECT sum(a), sum(b), count(c), round(sum(d), 6) FROM (SELECT bit_xor(n) OVER w a, \
             bit_and(n % 256) OVER w b, bool_or(n > 0) OVER w c, covar_pop(y, x) OVER w d FROM t WHERE \
             i < 5000 WINDOW w AS (PARTITION BY few ORDER BY i ROWS BETWEEN 7 PRECEDING AND 2 \
             FOLLOWING))",
            &["1000733738738,97936,5000,501.113237"],
        ),
    ];
    for threads in [1, 8] {
        rows(c, &format!("SET threads = {threads}"));
        for (sql, expected) in cases {
            assert_eq!(rows(c, sql), *expected, "{threads} threads: {sql}");
        }
    }
}

const BITS: &str = "bit_xor(n), bit_and(n), bit_or(i), bool_and(n > 0), bool_or(n < 0)";
const NUMBERS: &str = "corr(y, x), covar_samp(y, x), regr_r2(y, x), regr_intercept(y, x), regr_count(y, x), \
                       skewness(y), kurtosis(x), product(1 + y / 1e6), fsum(y), favg(x)";

/// To the last bit, whatever the number of threads and the room for the groups.
#[test]
fn threads_and_limits_change_nothing() {
    let directory = std::env::temp_dir().join(format!("pintail-typed-states-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let db = Database::open_in_memory().unwrap();
    let c = &mut db.connect().unwrap();
    rows(c, TABLE);
    rows(c, &format!("SET temp_directory = '{}'", directory.display()));
    for aggregates in [BITS, NUMBERS] {
        for by in ["few", "many", "'group ' || many"] {
            let sql = format!(
                "SELECT count(*), sum(hash(g, r)) FROM (SELECT {by} AS g, ROW({aggregates}) AS r FROM t GROUP BY {by})"
            );
            rows(c, "SET threads = 1");
            let expected = rows(c, &sql);
            for (threads, limit) in [(8, "4GB"), (1, "16MB"), (4, "16MB")] {
                rows(c, &format!("SET threads = {threads}"));
                rows(c, &format!("SET memory_limit = '{limit}'"));
                assert_eq!(rows(c, &sql), expected, "{threads} threads, {limit}: {sql}");
            }
            rows(c, "SET memory_limit = '4GB'");
        }
    }
    let _ = std::fs::remove_dir_all(&directory);
}

/// Exported states finalize to the result, and windows give what a group of the same rows does.
#[test]
fn states_and_windows_agree_with_groups() {
    let db = Database::open_in_memory().unwrap();
    let c = &mut db.connect().unwrap();
    rows(c, TABLE);
    for aggregate in [
        "bit_xor(n)",
        "bool_and(n > 0)",
        "corr(y, x)",
        "regr_sxy(y, x)",
        "kurtosis(y)",
        "fsum(x)",
    ] {
        let differ = format!(
            "SELECT count(*) FROM (SELECT many, {aggregate} AS a, finalize({aggregate} EXPORT_STATE) AS b FROM t \
             GROUP BY many) WHERE a IS DISTINCT FROM b"
        );
        assert_eq!(rows(c, &differ), ["0"], "{differ}");
        let differ = format!(
            "SELECT count(*) FROM (SELECT many, {aggregate} OVER (PARTITION BY many ORDER BY i ROWS BETWEEN UNBOUNDED \
             PRECEDING AND UNBOUNDED FOLLOWING) AS a FROM t) JOIN (SELECT many, {aggregate} AS b FROM t GROUP BY many) \
             USING (many) WHERE a IS DISTINCT FROM b"
        );
        assert_eq!(rows(c, &differ), ["0"], "{differ}");
    }
}
