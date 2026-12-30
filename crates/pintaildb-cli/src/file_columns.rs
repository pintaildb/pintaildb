//! `.files`: the files a pattern matches and the columns in which they differ.

/// The files of one column that have one type, or lack the column.
#[derive(Debug, PartialEq, Eq)]
pub struct Variant {
    pub column: String,
    /// `None`: these files do not have the column
    pub ty: Option<String>,
    pub files: usize,
    pub first: usize,
    pub last: usize,
}

/// Of files with these `(name, type)` columns, one entry for each type of each column that is not the same in every
/// file, in the order the columns are first seen. Empty when all files have the same columns. Names are matched
/// without regard to case, as the engine matches them, and shown as first seen.
pub fn differences(files: &[Vec<(String, String)>]) -> Vec<Variant> {
    let mut names: Vec<&str> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (name, _) in files.iter().flatten() {
        if seen.insert(name.to_lowercase()) {
            names.push(name);
        }
    }
    let by_name: Vec<std::collections::HashMap<String, &str>> = files
        .iter()
        .map(|columns| {
            columns
                .iter()
                .map(|(name, ty)| (name.to_lowercase(), ty.as_str()))
                .collect()
        })
        .collect();
    let mut differences = Vec::new();
    for name in names {
        let key = name.to_lowercase();
        let mut variants: Vec<Variant> = Vec::new();
        for (file, columns) in by_name.iter().enumerate() {
            let ty = columns.get(&key).map(|ty| ty.to_string());
            match variants.iter_mut().find(|variant| variant.ty == ty) {
                Some(variant) => {
                    variant.files += 1;
                    variant.last = file;
                }
                None => variants.push(Variant {
                    column: name.to_string(),
                    ty,
                    files: 1,
                    first: file,
                    last: file,
                }),
            }
        }
        if variants.len() > 1 {
            differences.append(&mut variants);
        }
    }
    differences
}

/// The length of the folder, with its separator, that all of `paths` are in: what a listing need not repeat.
pub fn shared_folder(paths: &[String]) -> usize {
    let folder = |path: &str| path.rfind(['/', '\\']).map_or(0, |at| at + 1);
    let Some(first) = paths.first() else {
        return 0;
    };
    let mut length = folder(first);
    while length > 0 && !paths.iter().all(|path| path.starts_with(&first[..length])) {
        length = folder(&first[..length - 1]);
    }
    length
}

#[cfg(test)]
mod tests {
    use super::*;

    fn columns(columns: &[(&str, &str)]) -> Vec<(String, String)> {
        columns.iter().map(|(n, t)| (n.to_string(), t.to_string())).collect()
    }

    #[test]
    fn only_columns_that_differ_are_listed() {
        let files = [
            columns(&[("a", "BIGINT"), ("b", "\"NULL\"")]),
            columns(&[("a", "BIGINT"), ("b", "DOUBLE"), ("c", "VARCHAR")]),
            columns(&[("a", "BIGINT"), ("b", "\"NULL\"")]),
        ];
        let found: Vec<_> = differences(&files)
            .into_iter()
            .map(|v| (v.column, v.ty, v.files, v.first, v.last))
            .collect();
        let text = |s: &str| Some(s.to_string());
        assert_eq!(
            found,
            [
                ("b".to_string(), text("\"NULL\""), 2, 0, 2),
                ("b".to_string(), text("DOUBLE"), 1, 1, 1),
                ("c".to_string(), None, 2, 0, 2),
                ("c".to_string(), text("VARCHAR"), 1, 1, 1),
            ]
        );
        assert_eq!(differences(&files[..1]), []);
    }

    #[test]
    fn names_that_differ_in_case_are_one_column() {
        let files = [
            columns(&[("airport_fee", "DOUBLE")]),
            columns(&[("Airport_fee", "DOUBLE")]),
        ];
        assert_eq!(differences(&files), []);
        let files = [
            columns(&[("airport_fee", "DOUBLE")]),
            columns(&[("Airport_fee", "INTEGER")]),
        ];
        let names: Vec<_> = differences(&files).into_iter().map(|v| v.column).collect();
        assert_eq!(names, ["airport_fee", "airport_fee"]);
    }

    #[test]
    fn the_shared_folder_is_whole_folders() {
        let paths = |paths: &[&str]| paths.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        assert_eq!(shared_folder(&paths(&["d/a1", "d/a2"])), 2);
        assert_eq!(shared_folder(&paths(&["d/x/a", "d/y/a"])), 2);
        assert_eq!(shared_folder(&paths(&["a", "b"])), 0);
        assert_eq!(shared_folder(&[]), 0);
    }
}
