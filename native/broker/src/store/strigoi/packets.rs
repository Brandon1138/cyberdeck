use super::*;
use indexmap::IndexMap;
use sha2::{Digest, Sha256};
const PAGE: usize = 32768;
fn source_key(s: &Value) -> Result<String> {
    hash(&json!([
        s["kind"],
        s["id"],
        s["revision"],
        s["sha256"],
        s["part"]
    ]))
}
fn group_key(s: &Value) -> Result<String> {
    Ok(jsjson::stringify(&json!([
        s["kind"],
        s["id"],
        s["revision"],
        s["sha256"]
    ]))?)
}
fn check(s: &Value) -> Result<()> {
    archive::source(s)?;
    if s["coverageSourceId"] != source_key(s)? {
        return Err(plain("STRIGOI_SOURCE_CORRUPT"));
    }
    Ok(())
}
pub fn references(state: &Value) -> impl Iterator<Item = &Value> {
    [&state["latestPacket"], &state["transition"]["packet"]]
        .into_iter()
        .chain(
            list(state, "continuityReceipts")
                .iter()
                .map(|r| &r["packet"]),
        )
        .filter(|r| !r.is_null())
}
impl StrigoiStore {
    pub fn copy_source(
        &self,
        kind: &str,
        id: &str,
        revision: &str,
        text: &str,
        ids: &[String],
    ) -> Result<Vec<Value>> {
        let mut ids = ids.to_vec();
        ids.sort();
        ids.dedup();
        let digest = wire::digest(text);
        let mut offset = 0;
        let mut out = Vec::new();
        loop {
            let mut end = text.len().min(offset + PAGE);
            while !text.is_char_boundary(end) {
                end -= 1
            }
            let copy = self.put("strigoi-source", &text[offset..end])?;
            let mut source = json!({"kind":kind,"id":id,"revision":revision,"sha256":digest,"part":out.len(),"sessionIds":ids,"copy":copy});
            source["coverageSourceId"] = source_key(&source)?.into();
            out.push(archive::source(&source)?);
            if end == text.len() {
                break;
            }
            offset = end;
        }
        Ok(out)
    }
    pub fn verify(&self, rows: &[Value]) -> Result<()> {
        let mut groups = IndexMap::<String, Vec<&Value>>::new();
        for row in rows {
            check(row)?;
            groups.entry(group_key(row)?).or_default().push(row);
        }
        for group in groups.values_mut() {
            group.sort_by_key(|r| number(r, "part"));
            let mut digest = Sha256::new();
            for (index, row) in group.iter().enumerate() {
                if row["part"] != index {
                    return Err(plain("STRIGOI_SOURCE_PART_MISSING"));
                }
                let content = self.get(&row["copy"])?;
                if content.len() > PAGE {
                    return Err(plain("STRIGOI_SOURCE_TOO_LARGE"));
                }
                digest.update(content);
            }
            if group[0]["sha256"] != hex::encode(digest.finalize()) {
                return Err(plain("STRIGOI_SOURCE_CORRUPT"));
            }
        }
        Ok(())
    }
    pub fn original(&self, rows: &mut [Value]) -> Result<String> {
        let Some(first) = rows.first() else {
            return Err(plain("STRIGOI_SOURCE_GROUP_MISMATCH"));
        };
        let key = group_key(first)?;
        for row in rows.iter() {
            if group_key(row)? != key {
                return Err(plain("STRIGOI_SOURCE_GROUP_MISMATCH"));
            }
        }
        self.verify(rows)?;
        rows.sort_by_key(|r| number(r, "part"));
        let mut out = String::new();
        for row in rows {
            out.push_str(&self.get(&row["copy"])?)
        }
        Ok(out)
    }
    fn write_index(&self, leaves: &[Value]) -> Result<Value> {
        let body = if leaves.len() == 1 {
            jsjson::stringify(&leaves[0])?
        } else {
            let (left, right) = leaves.split_at(leaves.len() / 2);
            jsjson::stringify(
                &json!({"left":{"ref":self.write_index(left)?,"count":left.len()},
                "right":{"ref":self.write_index(right)?,"count":right.len()}}),
            )?
        };
        self.put("strigoi-page-index", &body)
    }
    pub fn write_packet(&self, author: &Value, prose: &str, sources: &[Value]) -> Result<Value> {
        let created = self.env.now();
        let coverage = self.env.uuid();
        let mut packet = schema::parse(
            "packet",
            &json!({"schemaVersion":2,"author":author,"prose":prose,
            "createdAt":created,"coverageId":coverage,"sourceCount":0}),
        )?;
        if jsjson::node_utf8(prose).len() > PAGE {
            return Err(plain("Prose exceeds UTF-8 byte limit"));
        }
        self.verify(sources)?;
        let mut unique = IndexMap::new();
        for source in sources {
            unique.insert(
                string(source, "coverageSourceId")?,
                archive::source(source)?,
            );
        }
        let mut leaves = Vec::new();
        let mut page = Vec::new();
        let mut bytes = 0;
        let mut offset = 0;
        let mut flush = |rows: &mut Vec<&Value>| -> Result<()> {
            if !rows.is_empty() {
                let body = jsjson::stringify(&json!({"sources":rows}))?;
                leaves.push(json!({"page":self.put("strigoi-inventory",&body)?,"offset":offset}));
                offset += rows.len();
                rows.clear();
            }
            Ok(())
        };
        for source in unique.values() {
            let size = self.get(&source["copy"])?.len();
            if size > PAGE {
                return Err(plain("STRIGOI_SOURCE_TOO_LARGE"));
            }
            if page.len() == 64 || bytes + size > PAGE {
                flush(&mut page)?;
                bytes = 0;
            }
            page.push(source);
            bytes += size;
        }
        flush(&mut page)?;
        packet["sourceCount"] = unique.len().into();
        if !leaves.is_empty() {
            packet["inventory"] = self.write_index(&leaves)?;
            packet["inventoryPages"] = leaves.len().into();
        }
        let body = jsjson::stringify(&packet)?;
        if body.len() > 256 * 1024 {
            return Err(plain("STRIGOI_MANIFEST_TOO_LARGE"));
        }
        let mut reference = self.put("strigoi-packet", &body)?;
        reference["coverageId"] = coverage.into();
        Ok(reference)
    }
    fn decode(&self, name: &str, r: &Value) -> Result<Value> {
        let body = self.get(r)?;
        if name == "packet" && body.len() > 256 * 1024 {
            return Err(plain("STRIGOI_MANIFEST_TOO_LARGE"));
        }
        schema::parse(name, &*jsjson::document(&body)?)
    }
    fn page_texts(&self, page: &mut Value) -> Result<()> {
        let mut bytes = 0;
        for row in page["sources"]
            .as_array_mut()
            .ok_or_else(super::super::corrupt)?
        {
            check(row)?;
            let content = self.get(&row["copy"])?;
            bytes += content.len();
            row["text"] = jsjson::from_utf16(content.encode_utf16()).into();
        }
        if bytes > PAGE {
            return Err(plain("STRIGOI_SOURCE_TOO_LARGE"));
        }
        Ok(())
    }
    /// Full inventory traversal only. External cursor reads stay in R3b.
    /// Authenticate each Merkle node before following either child.
    pub fn visit_packet(
        &self,
        r: &Value,
        mut visit: impl FnMut(&Value, Value) -> Result<()>,
    ) -> Result<()> {
        let packet = self.decode("packet", r)?;
        if packet["coverageId"] != r["coverageId"] {
            return Err(plain("STRIGOI_COVERAGE_MISMATCH"));
        }
        let total = number(&packet, "sourceCount");
        let v2 = packet["schemaVersion"] == 2;
        let pages = number(&packet, "inventoryPages");
        let inventory = &packet["inventory"];
        let invalid = || plain("STRIGOI_INVENTORY_COUNT");
        if jsjson::node_utf8(string(&packet, "prose")?).len() > PAGE
            || (total == 0) != inventory.is_null()
            || (v2 && total > 0) != (pages > 0)
        {
            return Err(invalid());
        }
        if total == 0 {
            return visit(&packet, json!([]));
        }
        if v2 {
            let depth = 1 + (pages - 1).checked_ilog2().map_or(0, |n| n + 1);
            let mut stack = vec![(inventory.clone(), pages, 1)];
            while let Some((r, n, d)) = stack.pop() {
                let node = self.decode("node", &r)?;
                if d > depth || hash(&node)? != r["sha256"] {
                    return Err(plain("STRIGOI_INVALID_CURSOR"));
                }
                if let Some(leaf) = node.get("page") {
                    if n != 1 {
                        return Err(plain("STRIGOI_INVALID_CURSOR"));
                    }
                    let mut page = self.decode("page", leaf)?;
                    let end = number(&node, "offset") + list(&page, "sources").len() as u64;
                    if page.get("next").is_some()
                        || end > total
                        || (stack.is_empty() && end != total)
                    {
                        return Err(invalid());
                    }
                    self.page_texts(&mut page)?;
                    visit(&packet, page["sources"].take())?;
                } else {
                    if number(&node["left"], "count") + number(&node["right"], "count") != n {
                        return Err(plain("STRIGOI_INVALID_CURSOR"));
                    }
                    for key in ["right", "left"] {
                        stack.push((node[key]["ref"].clone(), number(&node[key], "count"), d + 1));
                    }
                }
            }
        } else {
            let mut r = inventory.clone();
            let mut seen = HashSet::new();
            let mut count = 0;
            while !r.is_null() {
                if !seen.insert(string(&r, "artifactId")?.to_owned()) {
                    return Err(plain("STRIGOI_INVENTORY_CYCLE"));
                }
                let mut page = self.decode("page", &r)?;
                count += list(&page, "sources").len() as u64;
                r = page.get_mut("next").map(Value::take).unwrap_or_default();
                if count > total || (r.is_null() && count != total) {
                    return Err(invalid());
                }
                self.page_texts(&mut page)?;
                visit(&packet, page["sources"].take())?;
            }
        }
        Ok(())
    }
}
