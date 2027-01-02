//! Which tables call a macro. An expression of a table has only the name of the macro as it was written, so what is meant
//! is found again here, together with whether that is certain.

use super::{Catalog, DEFAULT_SCHEMA, SchemaCatalogEntry, TEMP_SCHEMA, TableConstraint, TableOrView};
use pintaildb_parser::ast::{Expr, ExprKind, MacroBody, QualifiedName};
use std::sync::Arc;

/// Whether a built-in function has the name, which the binder knows.
pub type IsBuiltIn = fn(&str) -> bool;

/// A table that calls a macro.
pub struct TableDependent {
    pub schema: Arc<SchemaCatalogEntry>,
    pub table: String,
    /// whether no other macro can be meant, so that CASCADE may drop the table
    pub certain: bool,
}

/// A scalar macro that is dropped, or one that calls it.
struct CalledMacro {
    schema: String,
    name: String,
    /// as in `TableDependent`
    certain: bool,
}

/// Whether `call`, in an expression of an entry of `owner`, calls one of `macros`, and if so whether that is certain: the
/// expression has only the name as it was written.
fn calls_macro(
    catalog: &Catalog,
    owner: &SchemaCatalogEntry,
    call: &QualifiedName,
    macros: &[CalledMacro],
    is_built_in: IsBuiltIn,
) -> Option<bool> {
    if !macros.iter().any(|called| called.name.eq_ignore_ascii_case(&call.name)) {
        return None;
    }
    let one_of = |schema: &str| {
        macros
            .iter()
            .find(|called| called.schema.eq_ignore_ascii_case(schema) && called.name.eq_ignore_ascii_case(&call.name))
            .map(|called| called.certain)
    };
    let written: Vec<&String> = call.qualification.iter().filter(|q| !q.is_empty()).collect();
    if let Some(last) = written.last() {
        // `database.macro` is in `main`
        let in_main = written.len() == 1 && catalog.get_schema(last).is_none();
        // (three parts can name another database)
        let certain = written.len() == 1 || written[0].eq_ignore_ascii_case(&catalog.name);
        return one_of(if in_main { DEFAULT_SCHEMA } else { last }).map(|called| called && certain);
    }
    let own = owner.ident();
    let with_name: Vec<String> = catalog
        .schemas()
        .iter()
        .filter(|schema| schema.get_macro(&call.name, false).is_some_and(|entry| !entry.internal))
        .map(|schema| schema.ident())
        // what stays depends on nothing temporary
        .filter(|schema| own.eq_ignore_ascii_case(TEMP_SCHEMA) || !schema.eq_ignore_ascii_case(TEMP_SCHEMA))
        .collect();
    let only = with_name.len() == 1;
    // the schema of the entry comes first, then `main`, and the built-in functions before the other schemas, one of
    // which was on the search path when the entry was created
    let nearest = [own.as_str(), DEFAULT_SCHEMA]
        .into_iter()
        .find(|schema| with_name.iter().any(|with| with.eq_ignore_ascii_case(schema)));
    match nearest {
        Some(schema) => one_of(schema).map(|called| called && only),
        None if is_built_in(&call.name) => None,
        None => with_name
            .iter()
            .find_map(|schema| one_of(schema))
            .map(|called| called && only),
    }
}

/// [`calls_macro`] for all calls in `expressions`: certain if one of them is.
fn call_macros(
    catalog: &Catalog,
    owner: &SchemaCatalogEntry,
    expressions: &mut [Expr],
    macros: &[CalledMacro],
    is_built_in: IsBuiltIn,
) -> Option<bool> {
    let mut certain = None;
    for expression in expressions {
        pintaildb_parser::transformer::visit_expr_mut(expression, &mut |e: &mut Expr| {
            if let ExprKind::Function(function) = &e.kind
                && let Some(sure) = calls_macro(catalog, owner, &function.name, macros, is_built_in)
            {
                certain = Some(sure || certain == Some(true));
            }
        });
    }
    certain
}

/// The tables of `catalog` whose generated columns, defaults or checks call the scalar macro `name` of `schema`, or
/// another one that calls it.
pub fn table_dependents(catalog: &Catalog, schema: &str, name: &str, is_built_in: IsBuiltIn) -> Vec<TableDependent> {
    let mut macros = vec![CalledMacro {
        schema: schema.to_string(),
        name: name.to_string(),
        certain: true,
    }];
    loop {
        let before = macros.len();
        for owner in catalog.schemas() {
            for entry in owner.macro_entries(false) {
                let schema = owner.ident();
                let known = |called: &CalledMacro| {
                    called.schema.eq_ignore_ascii_case(&schema) && called.name.eq_ignore_ascii_case(&entry.name)
                };
                if entry.internal || macros.iter().any(known) {
                    continue;
                }
                let mut bodies: Vec<Expr> = (entry.macros.iter())
                    .filter_map(|m| match &m.body {
                        MacroBody::Scalar(body) => Some((**body).clone()),
                        _ => None,
                    })
                    .collect();
                if let Some(certain) = call_macros(catalog, &owner, &mut bodies, &macros, is_built_in) {
                    macros.push(CalledMacro {
                        schema,
                        name: entry.name.clone(),
                        certain,
                    });
                }
            }
        }
        if macros.len() == before {
            break;
        }
    }
    let mut found = Vec::new();
    for owner in catalog.schemas() {
        for entry in owner.tables_and_views() {
            let TableOrView::Table(table) = entry else {
                continue;
            };
            let mut expressions: Vec<Expr> = table.generated.iter().map(|column| column.expr.clone()).collect();
            for constraint in &table.constraints {
                if let TableConstraint::Check { parsed, .. } = constraint {
                    expressions.push((**parsed).clone());
                }
            }
            for text in table.columns.iter().filter_map(|column| column.default_text.as_deref()) {
                expressions.extend(pintaildb_parser::parse_expression(text));
            }
            if let Some(certain) = call_macros(catalog, &owner, &mut expressions, &macros, is_built_in) {
                found.push(TableDependent {
                    schema: owner.clone(),
                    table: table.name.clone(),
                    certain,
                });
            }
        }
    }
    found
}
