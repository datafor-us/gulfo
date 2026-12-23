//! Choosing a dataset of a library through its facets (SPEC §8.3).

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use crate::cascade::{Item, key, option, ordered, pick, same};

/// Merge child libraries' `facets` lists into the parent's: names the parent declares keep
/// its declaration and position, and the child's other facets follow (SPEC §8.3).
pub fn merge(lists: &[&[Value]]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for l in lists {
        for f in l.iter() {
            if let Some(it) = Item::parse(f)
                && !out.iter().any(|o| Item::parse(o).is_some_and(|x| x.name == it.name))
            {
                out.push(f.clone());
            }
        }
    }
    out
}

/// A record's value of facet `name`; null when it lacks it.
pub fn facet(rec: &Value, name: &str) -> Value {
    rec.get("attrs").and_then(|a| a.get("facets")).and_then(|f| f.get(name)).cloned().unwrap_or(Value::Null)
}

/// A dataset's display name: its title, else its id.
pub fn title(rec: &Value) -> String {
    rec.get("title").or_else(|| rec.get("id")).and_then(Value::as_str).unwrap_or("").to_string()
}

/// The facet and dataset choices for `records` (dataset records with an `id`), and the
/// index of the chosen record. `requested` holds facet values; `dataset` the requested id,
/// which, when it matches a record, also fixes the facets.
pub fn cascade(
    facets: &[Value],
    records: &[Value],
    requested: &Map<String, Value>,
    dataset: Option<&str>,
) -> (Vec<Value>, Map<String, Value>, Option<usize>) {
    let items: Vec<Item> = facets.iter().filter_map(Item::parse).collect();
    // a requested dataset wins over requested facets, so a link to a dataset opens it
    let target = dataset.and_then(|id| records.iter().find(|r| r.get("id").and_then(Value::as_str) == Some(id)));
    let mut rows = vec![true; records.len()];
    let mut choices = Vec::new();
    let mut selection = Map::new();
    for it in &items {
        let vals: Vec<Value> = records.iter().map(|r| facet(r, &it.name)).collect();
        let mut opts = ordered(it, &vals, false);
        // "none" goes last
        if let Some(i) = opts.iter().position(Value::is_null) {
            let n = opts.remove(i);
            opts.push(n);
        }
        let here: HashSet<String> = vals.iter().zip(&rows).filter(|(_, r)| **r).map(|(v, _)| key(v)).collect();
        let avail: Vec<bool> = opts.iter().map(|v| here.contains(&key(v))).collect();
        let want = target.map(|t| facet(t, &it.name));
        let Some(i) = pick(&opts, &avail, want.as_ref().or(requested.get(&it.name)), None) else { continue };
        let v = opts[i].clone();
        for (r, x) in rows.iter_mut().zip(&vals) {
            *r = *r && same(x, &v);
        }
        let mut c = json!({
            "stage": "facet",
            "key": it.name,
            "long_name": it.long_name.clone().unwrap_or_else(|| it.name.clone()),
            "options": opts.iter().zip(&avail).map(|(o, &a)| option(it, o, a)).collect::<Vec<_>>(),
            "value": v,
        });
        if let Some(d) = &it.description {
            c["description"] = d.clone().into();
        }
        choices.push(c);
        selection.insert(it.name.clone(), v);
    }
    let matching: Vec<usize> = (0..records.len()).filter(|&i| rows[i]).collect();
    let ids: Vec<&str> = matching.iter().map(|&i| records[i].get("id").and_then(Value::as_str).unwrap_or("")).collect();
    let chosen = dataset.and_then(|d| ids.iter().position(|&x| x == d)).or(if matching.is_empty() { None } else { Some(0) });
    let options: Vec<Value> = matching
        .iter()
        .map(|&i| {
            let r = &records[i];
            let mut o = json!({"value": r["id"], "label": title(r), "available": true});
            if let Some(d) = r.get("description") {
                o["description"] = d.clone();
            }
            o
        })
        .collect();
    choices.push(json!({
        "stage": "dataset",
        "key": "dataset",
        "long_name": "Dataset",
        "options": options,
        "value": chosen.map(|c| ids[c]),
    }));
    (choices, selection, chosen.map(|c| matching[c]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(id: &str, facets: Value) -> Value {
        json!({"id": id, "title": id.to_uppercase(), "attrs": {"facets": facets}})
    }

    #[test]
    fn facets_narrow_datasets() {
        let recs = vec![
            rec("a", json!({"model": "hydro", "var": "stage"})),
            rec("b", json!({"model": "hydro", "var": "salinity"})),
            rec("c", json!({"model": "wetland", "var": "land"})),
            rec("d", json!({})),
        ];
        let facets = vec![json!({"name": "model", "labels": [{"value": "wetland", "label": "Wetlands"}]}), json!("var")];
        let (ch, sel, i) = cascade(&facets, &recs, &Map::new(), None);
        // labelled first, the rest sorted, none last
        let labels: Vec<&str> = ch[0]["options"].as_array().unwrap().iter().map(|o| o["label"].as_str().unwrap()).collect();
        assert_eq!(labels, ["Wetlands", "hydro", "none"]);
        assert_eq!(sel["model"], "wetland");
        assert_eq!(i, Some(2));
        let req = json!({"model": "hydro", "var": "stage"}).as_object().unwrap().clone();
        let (ch, _, i) = cascade(&facets, &recs, &req, None);
        assert_eq!(i, Some(0));
        assert_eq!(ch[2]["options"].as_array().unwrap().len(), 1);
        // a requested dataset fixes the facets
        let (_, sel, i) = cascade(&facets, &recs, &req, Some("d"));
        assert_eq!((sel["model"].clone(), i), (Value::Null, Some(3)));
        // without facets, one dataset list
        let (ch, _, i) = cascade(&[], &recs, &Map::new(), Some("b"));
        assert_eq!((ch.len(), i), (1, Some(1)));
    }

    #[test]
    fn merge_keeps_parent_declarations() {
        let p = vec![json!({"name": "a", "long_name": "A"}), json!("b")];
        let c = vec![json!("c"), json!({"name": "a", "long_name": "child"})];
        let m = merge(&[&p, &c]);
        assert_eq!(m, vec![json!({"name": "a", "long_name": "A"}), json!("b"), json!("c")]);
    }
}
