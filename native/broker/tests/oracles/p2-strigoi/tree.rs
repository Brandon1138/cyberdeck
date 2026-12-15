use super::*;
type Tree = BTreeMap<String, (u32, Option<Vec<u8>>, Option<String>)>;

// Only the coordination hold embeds the absolute root inside a hash.
// Verify the TS tokenized hash before expanding the same ordered preimage.
fn expand(root: &Path, name: &str, body: &str) -> Vec<u8> {
    let path = root.to_str().unwrap();
    let mut expanded = body.replace("$ROOT", path);
    if name == "orchestration/strigoi/records.jsonl" && body.contains("$ROOT") {
        use sha2::{Digest, Sha256};
        let row = jsjson::parse(body.lines().last().unwrap()).unwrap();
        let data = jsjson::stringify(&json!({"expected":1,"next":row["state"]})).unwrap();
        let old = hex::encode(Sha256::digest(&data));
        assert_eq!(row["requestHash"], old);
        expanded = expanded.replace(
            &old,
            &hex::encode(Sha256::digest(data.replace("$ROOT", path))),
        );
    }
    expanded.into_bytes()
}
pub(super) fn expected(root: &Path, entries: &Value) -> Tree {
    let mut files = Tree::new();
    for (name, row) in entries.as_object().unwrap() {
        let bytes = if let Some(body) = row["body"].as_str() {
            Some(expand(root, name, body))
        } else {
            row["base64"].as_str().map(|s| STANDARD.decode(s).unwrap())
        };
        files.insert(
            name.clone(),
            (
                row["mode"].as_u64().unwrap() as u32,
                bytes,
                row["link"].as_str().map(str::to_owned),
            ),
        );
    }
    files
}
pub(super) fn snapshot(root: &Path) -> Tree {
    fn walk(root: &Path, path: &Path, files: &mut Tree) {
        for entry in fs::read_dir(path).unwrap() {
            let file = entry.unwrap().path();
            let meta = fs::symlink_metadata(&file).unwrap();
            assert!(meta.is_dir() || meta.is_file() || meta.is_symlink());
            files.insert(
                file.strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned(),
                (
                    meta.permissions().mode() & 0o777,
                    meta.is_file().then(|| fs::read(&file).unwrap()),
                    meta.is_symlink()
                        .then(|| fs::read_link(&file).unwrap().to_str().unwrap().to_owned()),
                ),
            );
            if meta.is_dir() {
                walk(root, &file, files)
            }
        }
    }
    let mut files = Tree::new();
    walk(root, root, &mut files);
    files
}
pub(super) fn compare(actual: &Tree, want: &Tree) {
    assert_eq!(
        actual.keys().collect::<Vec<_>>(),
        want.keys().collect::<Vec<_>>()
    );
    for (name, (mode, body, link)) in want {
        assert_eq!(&actual[name].2, link, "link {name}");
        // Symlink permission bits are platform noise: Linux always reports
        // 0777, macOS applies the umask. Neither uses them for access.
        if link.is_none() {
            assert_eq!(actual[name].0, *mode, "mode {name}");
        }
        let got = &actual[name].1;
        if got != body {
            let show =
                |v: &Option<Vec<u8>>| v.as_ref().map(|b| String::from_utf8_lossy(b).into_owned());
            panic!(
                "bytes at {name}\nactual {:?}\nexpected {:?}",
                show(got),
                show(body)
            );
        }
    }
}
pub(super) fn fixture(name: &str) -> Value {
    let body = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/oracles/p2-strigoi/{name}.json")),
    )
    .unwrap();
    jsjson::parse(&body).unwrap()
}
pub(super) fn seed(root: &Path, entries: &Value) {
    for (name, (mode, body, link)) in expected(root, entries) {
        let file = root.join(name);
        if let Some(link) = link {
            std::os::unix::fs::symlink(link, file).unwrap();
            continue;
        }
        if let Some(bytes) = body {
            fs::write(&file, bytes).unwrap()
        } else {
            fs::create_dir(&file).unwrap()
        }
        fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
    }
}
