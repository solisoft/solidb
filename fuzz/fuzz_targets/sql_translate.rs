#![no_main]

use libfuzzer_sys::fuzz_target;

// SQL -> SDBQL must never panic, and what it produces must parse: a
// translation the SDBQL parser refuses is a translator bug.
fuzz_target!(|data: &[u8]| {
    let Ok(sql) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(sdbql) = solidb::sql::translate_sql_to_sdbql(sql) {
        if let Err(e) = solidb::sdbql::parser::parse(&sdbql) {
            panic!("SQL {sql:?} became SDBQL {sdbql:?}, which does not parse: {e}");
        }
    }
});
