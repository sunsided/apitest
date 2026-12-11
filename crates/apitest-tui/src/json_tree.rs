//! A JSON value as a tree of rows that fold: the Call tab's response body.

use std::collections::BTreeSet;

use serde_json::Value;

/// One row of a JSON tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    /// How deep it is nested; the root is 0.
    pub(crate) depth: usize,
    /// Its JSON pointer, `""` for the root.
    pub(crate) pointer: String,
    /// `key: value` for a scalar, `key {3}` or `key [2]` for an object or
    /// array; the root has no key.
    pub(crate) text: String,
    /// Folded (`Some(true)`), unfolded (`Some(false)`), or a scalar or an
    /// empty object or array, which doesn't fold (`None`).
    pub(crate) folded: Option<bool>,
}

/// The rows of `value`, with the objects and arrays at the pointers in
/// `folded` folded.
pub(crate) fn rows(value: &Value, folded: &BTreeSet<String>) -> Vec<Row> {
    let mut out = vec![];
    walk(value, None, String::new(), 0, folded, &mut out);
    out
}

/// Adds `value`, under `key` at `pointer`, and unless it is folded its
/// children, to `out`.
fn walk(
    value: &Value,
    key: Option<&str>,
    pointer: String,
    depth: usize,
    folded: &BTreeSet<String>,
    out: &mut Vec<Row>,
) {
    let label = key.map_or_else(String::new, |k| format!("{k}: "));
    let children: Vec<(String, &Value)> = match value {
        Value::Object(m) => m.iter().map(|(k, v)| (k.clone(), v)).collect(),
        Value::Array(a) => a
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect(),
        scalar => {
            let text = format!("{label}{scalar}");
            out.push(Row {
                depth,
                pointer,
                text,
                folded: None,
            });
            return;
        }
    };

    let (open, close) = if value.is_object() {
        ('{', '}')
    } else {
        ('[', ']')
    };
    let fold = folded.contains(&pointer);
    let text = match (children.len(), fold) {
        (0, _) => format!("{label}{open}{close}"),
        (n, true) => format!("{label}{open}…{close} {n}"),
        (n, false) => format!("{label}{open}{n}{close}"),
    };
    let foldable = (!children.is_empty()).then_some(fold);
    out.push(Row {
        depth,
        pointer: pointer.clone(),
        text,
        folded: foldable,
    });
    if fold {
        return;
    }

    for (k, v) in children {
        let child = format!("{pointer}/{}", k.replace('~', "~0").replace('/', "~1"));
        walk(v, Some(&k), child, depth + 1, folded, out);
    }
}

/// A JSON tree on screen: what is folded and which row is selected.
#[derive(Debug, Default)]
pub(crate) struct Folds {
    /// The pointers of the folded objects and arrays.
    pub(crate) folded: BTreeSet<String>,
    /// The selected row.
    pub(crate) cursor: usize,
}

impl Folds {
    /// Moves the selection by `by` rows within the `len` rows shown.
    pub(crate) fn step(&mut self, by: isize, len: usize) {
        self.cursor = self
            .cursor
            .saturating_add_signed(by)
            .min(len.saturating_sub(1));
    }

    /// Folds (`Some(true)`), unfolds (`Some(false)`) or toggles (`None`)
    /// the selected row of `rows`, if it folds.
    pub(crate) fn fold(&mut self, rows: &[Row], to: Option<bool>) {
        let Some(row) = rows.get(self.cursor) else {
            return;
        };
        let Some(now) = row.folded else {
            return;
        };

        if to.unwrap_or(!now) {
            self.folded.insert(row.pointer.clone());
        } else {
            self.folded.remove(&row.pointer);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The rows' text, indented two spaces per level.
    fn shown(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|r| format!("{}{}", "  ".repeat(r.depth), r.text))
            .collect()
    }

    #[test]
    fn objects_and_arrays_fold_and_unfold() {
        let v = json!({ "id": 7, "a/b": { "x": "y" }, "items": [1, { "n": null }], "e": [] });
        let mut folds = Folds::default();
        let all = rows(&v, &folds.folded);
        assert_eq!(
            shown(&all),
            [
                "{4}",
                "  a/b: {1}",
                "    x: \"y\"",
                "  e: []",
                "  id: 7",
                "  items: [2]",
                "    0: 1",
                "    1: {1}",
                "      n: null",
            ]
        );
        assert_eq!(all[1].pointer, "/a~1b");
        assert_eq!(all[3].folded, None);

        folds.step(5, all.len());
        folds.fold(&all, None);
        let some = rows(&v, &folds.folded);
        assert_eq!(shown(&some)[5..], ["  items: […] 2"]);

        // A scalar doesn't fold; unfolding brings the children back.
        folds.step(-1, some.len());
        folds.fold(&some, Some(true));
        assert_eq!(rows(&v, &folds.folded), some);
        folds.step(1, some.len());
        folds.fold(&some, Some(false));
        assert_eq!(rows(&v, &folds.folded), all);

        folds.step(-99, all.len());
        folds.fold(&all, Some(true));
        assert_eq!(shown(&rows(&v, &folds.folded)), ["{…} 4"]);
        folds.step(99, 1);
        assert_eq!(folds.cursor, 0);
    }

    #[test]
    fn a_scalar_body_is_one_row() {
        let r = rows(&json!("plain text"), &BTreeSet::new());
        assert_eq!(shown(&r), ["\"plain text\""]);
        let mut folds = Folds::default();
        folds.fold(&[], None);
        folds.fold(&r, None);
        assert!(folds.folded.is_empty());
    }
}
