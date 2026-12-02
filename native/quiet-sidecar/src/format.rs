use fdl_core::{docxml, shown, whiteboard};
use quick_xml::Reader;
use quick_xml::events::Event;
use serde_json::Value;

use crate::SidecarError;

/// Excalidraw element types supported by `fdl_core::board::restore::restore_element`.
/// Any other element `"type"` (e.g. a future widget or legacy `"selection"`) would be
/// silently dropped by `fdl_core::board::restore`, so sidecar rejects it explicitly.
pub const SUPPORTED_BOARD_ELEMENT_TYPES: &[&str] = &[
    "rectangle",
    "diamond",
    "ellipse",
    "text",
    "line",
    "draw",
    "arrow",
    "freedraw",
    "image",
    "frame",
    "magicframe",
    "iframe",
    "embeddable",
    "stickynote",
];

#[derive(Debug, Clone)]
pub struct DocxXmlInfo {
    /// Text extracted from `<title>...</title>`, or `None` if no `<title>` element exists.
    pub title: Option<String>,
}

/// Returns true when a payload starts like XML (after optional UTF-8 BOM and whitespace).
pub fn looks_like_xml(text: &str) -> bool {
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    trimmed.starts_with('<')
}

/// Strict validation of a DocxXML document without re-serializing it.
///
/// Design: raw-preserving validated round-trip.
/// - Rejects empty/malformed/non-DocxXML inputs with `INVALID_FORMAT`.
/// - Rejects unsupported XML constructs (`<!DOCTYPE>` / `<!ENTITY>`, unsupported embedded
///   Excalidraw element types or schema versions) with `UNSUPPORTED_CONSTRUCT`.
/// - Preserves unknown attributes on known elements, unknown block/inline tags, comments,
///   XML declarations, whitespace, and embedded board unknown JSON keys verbatim.
pub fn validate_docxml(xml: &str) -> Result<DocxXmlInfo, SidecarError> {
    let trimmed = xml.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err(SidecarError::invalid_format(
            "DocxXML body must not be empty",
        ));
    }

    // Fast-path check for DOCTYPE/ENTITY before `docxml_head`, which rejects `<!DOCTYPE>` as non-DocxXML.
    if contains_doctype_or_entity(xml) {
        return Err(SidecarError::unsupported_construct(
            "XML DOCTYPE/ENTITY declarations are not supported in DocxXML",
        ));
    }

    if !shown::docxml_head(xml.as_bytes()) {
        return Err(SidecarError::invalid_format(
            "content is not a valid DocxXML document (expected <title>, a DocxXML block tag, or <document>/<doc>/<fragment>)",
        ));
    }

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut stack: Vec<String> = Vec::new();
    let mut has_title = false;
    let mut excalidraw_wb_depth: Option<usize> = None;
    let mut excalidraw_wb_buf = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::DocType(_)) => {
                return Err(SidecarError::unsupported_construct(
                    "XML DOCTYPE/ENTITY declarations are not supported in DocxXML",
                ));
            }
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                let mut wb_type: Option<String> = None;
                for attr_res in e.attributes() {
                    let attr = attr_res.map_err(|err| {
                        SidecarError::invalid_format(format!(
                            "malformed XML attribute in <{name}>: {err}"
                        ))
                    })?;
                    let val = attr
                        .unescape_value()
                        .map_err(|err| {
                            SidecarError::invalid_format(format!(
                                "invalid XML attribute escape in <{name}>: {err}"
                            ))
                        })?
                        .into_owned();
                    if name == "whiteboard" && attr.key.as_ref() == b"type" {
                        wb_type = Some(val);
                    }
                }
                if name == "title" && stack.len() <= 1 {
                    has_title = true;
                }
                stack.push(name.clone());
                if name == "whiteboard" && wb_type.as_deref() == Some("excalidraw") {
                    excalidraw_wb_depth = Some(stack.len());
                    excalidraw_wb_buf.clear();
                }
            }
            Ok(Event::Empty(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                let mut wb_type: Option<String> = None;
                for attr_res in e.attributes() {
                    let attr = attr_res.map_err(|err| {
                        SidecarError::invalid_format(format!(
                            "malformed XML attribute in <{name}/>: {err}"
                        ))
                    })?;
                    let val = attr
                        .unescape_value()
                        .map_err(|err| {
                            SidecarError::invalid_format(format!(
                                "invalid XML attribute escape in <{name}/>: {err}"
                            ))
                        })?
                        .into_owned();
                    if name == "whiteboard" && attr.key.as_ref() == b"type" {
                        wb_type = Some(val);
                    }
                }
                if name == "title" && stack.is_empty() {
                    has_title = true;
                }
                if name == "whiteboard" && wb_type.as_deref() == Some("excalidraw") {
                    return Err(SidecarError::invalid_format(
                        "embedded <whiteboard type=\"excalidraw\"/> is missing scene JSON",
                    ));
                }
            }
            Ok(Event::End(e)) => {
                let end_name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                let Some(open_name) = stack.pop() else {
                    return Err(SidecarError::invalid_format(format!(
                        "unexpected closing XML tag </{end_name}>"
                    )));
                };
                if open_name != end_name {
                    return Err(SidecarError::invalid_format(format!(
                        "mismatched XML tags: <{open_name}> closed by </{end_name}>"
                    )));
                }
                if excalidraw_wb_depth == Some(stack.len() + 1) {
                    validate_embedded_board_scene(&excalidraw_wb_buf)?;
                    excalidraw_wb_depth = None;
                    excalidraw_wb_buf.clear();
                }
            }
            Ok(Event::Text(t)) => {
                let unescaped = t.unescape().map_err(|err| {
                    SidecarError::invalid_format(format!("invalid XML text/entity escape: {err}"))
                })?;
                if excalidraw_wb_depth.is_some() {
                    excalidraw_wb_buf.push_str(&unescaped);
                }
            }
            Ok(Event::CData(t)) => {
                let text = String::from_utf8_lossy(t.as_ref());
                if excalidraw_wb_depth.is_some() {
                    excalidraw_wb_buf.push_str(&text);
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                return Err(SidecarError::invalid_format(format!(
                    "malformed DocxXML: {err}"
                )));
            }
        }
    }

    if let Some(unclosed) = stack.last() {
        return Err(SidecarError::invalid_format(format!(
            "unclosed XML element <{unclosed}>"
        )));
    }

    // Confirm `fdl_core::docxml::parse` accepts the document and extract canonical title text.
    let parsed = docxml::parse(xml)
        .map_err(|err| SidecarError::invalid_format(format!("fdl_core docxml parse failed: {err}")))?;

    let title = if has_title {
        Some(parsed.title.text)
    } else {
        None
    };

    Ok(DocxXmlInfo { title })
}

fn contains_doctype_or_entity(xml: &str) -> bool {
    // Use quick_xml tokenizer without aborting on docxml_head so DOCTYPE inside comments is ignored.
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    loop {
        match reader.read_event() {
            Ok(Event::DocType(_)) => return true,
            Ok(Event::Eof) | Err(_) => return false,
            _ => {}
        }
    }
}

/// Surgically replace ONLY the inner content of `<title ...>...</title>`, keeping all attributes
/// (including `icon`, `cover`, and unknown attributes) and every byte outside `<title>` intact.
pub fn replace_docxml_title_text(xml: &str, new_title: &str) -> Result<String, SidecarError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut depth: usize = 0;
    let mut title_inner_start: Option<usize> = None;

    loop {
        let before = reader.buffer_position() as usize;
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.name();
                if name.as_ref() == b"title" && depth <= 1 && title_inner_start.is_none() {
                    title_inner_start = Some(reader.buffer_position() as usize);
                }
                depth += 1;
            }
            Ok(Event::Empty(e)) => {
                let name = e.name();
                if name.as_ref() == b"title" && depth <= 1 {
                    let after = reader.buffer_position() as usize;
                    let empty_tag = &xml[before..after];
                    let open_tag = empty_tag
                        .strip_suffix("/>")
                        .ok_or_else(|| SidecarError::invalid_format("malformed empty <title/> tag"))?;
                    let mut out = String::with_capacity(xml.len() + new_title.len() + 16);
                    out.push_str(&xml[..before]);
                    out.push_str(open_tag);
                    out.push('>');
                    out.push_str(&escape_xml_text(new_title));
                    out.push_str("</title>");
                    out.push_str(&xml[after..]);
                    return Ok(out);
                }
            }
            Ok(Event::End(e)) => {
                depth = depth.saturating_sub(1);
                if e.name().as_ref() == b"title" {
                    if let Some(inner_start) = title_inner_start {
                        let mut out = String::with_capacity(xml.len() + new_title.len());
                        out.push_str(&xml[..inner_start]);
                        out.push_str(&escape_xml_text(new_title));
                        out.push_str(&xml[before..]);
                        return Ok(out);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                return Err(SidecarError::invalid_format(format!(
                    "malformed DocxXML while updating title: {err}"
                )));
            }
        }
    }

    // No `<title>` element present: prepend one cleanly without disturbing existing blocks.
    Ok(format!("<title>{}</title>\n{xml}", escape_xml_text(new_title)))
}

fn escape_xml_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            _ => out.push(c),
        }
    }
    out
}

/// Validate a standalone `.excalidraw` board JSON document without re-serializing it.
///
/// Preserves all unknown top-level fields, unknown `appState` fields, unknown element fields,
/// and all `files` entries verbatim while rejecting malformed JSON (`INVALID_FORMAT`) and
/// unsupported schemas or element types (`UNSUPPORTED_CONSTRUCT`).
pub fn validate_board_json(json: &str) -> Result<(), SidecarError> {
    if json.trim().is_empty() {
        return Err(SidecarError::invalid_format(
            "board JSON must not be empty",
        ));
    }

    let val: Value = serde_json::from_str(json)
        .map_err(|err| SidecarError::invalid_format(format!("malformed board JSON: {err}")))?;

    let Some(obj) = val.as_object() else {
        return Err(SidecarError::invalid_format(
            "board JSON root must be an object",
        ));
    };

    match obj.get("type").and_then(Value::as_str) {
        Some("excalidraw") => {}
        Some("excalidrawlib") => {
            return Err(SidecarError::unsupported_construct(
                "Excalidraw library files (type=\"excalidrawlib\") are not supported as board documents",
            ));
        }
        Some(other) => {
            return Err(SidecarError::invalid_format(format!(
                "invalid board JSON type {other:?}; expected \"excalidraw\""
            )));
        }
        None => {
            return Err(SidecarError::invalid_format(
                "board JSON is missing string \"type\": \"excalidraw\"",
            ));
        }
    }

    if let Some(ver) = obj.get("version").filter(|v| !v.is_null()) {
        let Some(n) = ver.as_i64().or_else(|| {
            ver.as_f64()
                .filter(|f| f.is_finite() && f.fract() == 0.0)
                .map(|f| f as i64)
        }) else {
            return Err(SidecarError::invalid_format(
                "board JSON \"version\" must be an integer",
            ));
        };
        if !(1..=2).contains(&n) {
            return Err(SidecarError::unsupported_construct(format!(
                "unsupported Excalidraw schema version {n}; supported versions are 1 and 2"
            )));
        }
    }

    if let Some(elements) = obj.get("elements").filter(|v| !v.is_null()) {
        validate_board_elements(elements)?;
    }

    if let Some(app_state) = obj.get("appState").filter(|v| !v.is_null()) {
        if !app_state.is_object() {
            return Err(SidecarError::invalid_format(
                "board JSON \"appState\" must be an object",
            ));
        }
    }

    if let Some(files) = obj.get("files").filter(|v| !v.is_null()) {
        validate_board_files(files)?;
    }

    // Confirm `fdl_core::whiteboard::Board::from_file` can load the scene.
    whiteboard::Board::from_file(json)
        .map_err(|err| SidecarError::invalid_format(format!("fdl_core board load failed: {err}")))?;

    Ok(())
}

/// Validate the scene JSON embedded inside `<whiteboard type="excalidraw">...</whiteboard>`.
pub fn validate_embedded_board_scene(json: &str) -> Result<(), SidecarError> {
    if json.trim().is_empty() {
        return Err(SidecarError::invalid_format(
            "embedded <whiteboard type=\"excalidraw\"> scene JSON must not be empty",
        ));
    }
    let val: Value = serde_json::from_str(json).map_err(|err| {
        SidecarError::invalid_format(format!(
            "malformed JSON inside <whiteboard type=\"excalidraw\">: {err}"
        ))
    })?;
    let Some(obj) = val.as_object() else {
        return Err(SidecarError::invalid_format(
            "embedded <whiteboard type=\"excalidraw\"> scene JSON must be an object",
        ));
    };
    if let Some(elements) = obj.get("elements").filter(|v| !v.is_null()) {
        validate_board_elements(elements)?;
    }
    if let Some(files) = obj.get("files").filter(|v| !v.is_null()) {
        validate_board_files(files)?;
    }
    if whiteboard::Board::from_scene(json, whiteboard::DEFAULT_HEIGHT).is_none() {
        return Err(SidecarError::invalid_format(
            "fdl_core failed to load embedded <whiteboard type=\"excalidraw\"> scene",
        ));
    }
    Ok(())
}

fn validate_board_elements(elements: &Value) -> Result<(), SidecarError> {
    let Some(arr) = elements.as_array() else {
        return Err(SidecarError::invalid_format(
            "board JSON \"elements\" must be an array",
        ));
    };
    for (idx, item) in arr.iter().enumerate() {
        let Some(el) = item.as_object() else {
            return Err(SidecarError::invalid_format(format!(
                "board elements[{idx}] must be an object"
            )));
        };
        let Some(ty) = el.get("type").and_then(Value::as_str) else {
            return Err(SidecarError::invalid_format(format!(
                "board elements[{idx}] is missing string \"type\""
            )));
        };
        if !SUPPORTED_BOARD_ELEMENT_TYPES.contains(&ty) {
            return Err(SidecarError::unsupported_construct(format!(
                "unsupported board element type {ty:?} at elements[{idx}]"
            )));
        }
    }
    Ok(())
}

fn validate_board_files(files: &Value) -> Result<(), SidecarError> {
    let Some(map) = files.as_object() else {
        return Err(SidecarError::invalid_format(
            "board JSON \"files\" must be an object",
        ));
    };
    for (k, v) in map {
        if !v.is_object() {
            return Err(SidecarError::invalid_format(format!(
                "board files[{k:?}] must be an object"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch;
    use crate::journal::{JournalState, OpJournal, journal_path, now_iso8601_utc, save_journal_atomic, sha256_hex};
    use std::collections::HashSet;
    use std::env;
    use std::fs;
    use std::path::PathBuf;

    fn temp_lib(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "quiet-sidecar-fmt-{}-{}",
            name,
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(dir.join(".quiet")).unwrap();
        fs::write(
            dir.join(".quiet").join("format.json"),
            r#"{"format":6,"id":"fmt-test-lib"}"#,
        )
        .unwrap();
        dir
    }

    fn send(req: serde_json::Value, seen: &mut HashSet<PathBuf>) -> serde_json::Value {
        serde_json::from_str(&dispatch(&req.to_string(), seen)).unwrap()
    }

    #[test]
    fn docxml_all_blocks_fixture_round_trips_byte_for_byte() {
        let lib = temp_lib("docxml-fixture");
        let fixture = include_str!("/tmp/quiet-m0/quiet/crates/core/tests/fixtures/all-blocks.xml");
        let file = lib.join("AllBlocks.xml");
        fs::write(&file, fixture).unwrap();
        let orig_sha = sha256_hex(fixture.as_bytes());

        let mut seen = HashSet::new();
        let read_resp = send(
            serde_json::json!({
                "op": "read",
                "library": lib,
                "id": "AllBlocks.xml"
            }),
            &mut seen,
        );
        assert_eq!(read_resp["ok"], true, "{read_resp}");
        assert_eq!(read_resp["kind"], "doc");
        assert_eq!(read_resp["sha256"], orig_sha);
        assert_eq!(read_resp["body"].as_str().unwrap(), fixture);

        let save_resp = send(
            serde_json::json!({
                "op": "save",
                "op_id": "op-docxml-rt-1",
                "library": lib,
                "id": "AllBlocks.xml",
                "title": read_resp["title"],
                "body": read_resp["body"],
                "expected_sha256": orig_sha
            }),
            &mut seen,
        );
        assert_eq!(save_resp["ok"], true, "{save_resp}");
        assert_eq!(save_resp["sha256"], orig_sha);
        let after_bytes = fs::read(&file).unwrap();
        assert_eq!(sha256_hex(&after_bytes), orig_sha);
        assert_eq!(after_bytes, fixture.as_bytes());

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn docxml_single_block_edit_preserves_other_blocks_and_unknown_fields() {
        let lib = temp_lib("docxml-partial");
        let xml = concat!(
            "<title icon=\"🐱\" x-future-title=\"v2\">PartialDoc</title>\n",
            "<h1 x-future-h1=\"keep\">Heading One</h1>\n",
            "<p x-future-p='{\"a\":1}'>Original paragraph text</p>\n",
            "<ul>\n",
            "  <li>Item A</li>\n",
            "  <li>Item B</li>\n",
            "</ul>\n",
            "<pre lang=\"rust\"><code>fn main() {}</code></pre>\n",
            "<blockquote>\n",
            "  <p>Quote block</p>\n",
            "</blockquote>\n",
            "<x-future-block version=\"9\">{\"a\":1}</x-future-block>\n",
        );
        let file = lib.join("PartialDoc.xml");
        fs::write(&file, xml).unwrap();
        let sha0 = sha256_hex(xml.as_bytes());

        let mut seen = HashSet::new();
        let r = send(
            serde_json::json!({
                "op": "read",
                "library": lib,
                "id": "PartialDoc.xml"
            }),
            &mut seen,
        );
        assert_eq!(r["ok"], true, "{r}");
        let body = r["body"].as_str().unwrap();
        let edited = body.replace("Original paragraph text", "Edited paragraph text");

        let s = send(
            serde_json::json!({
                "op": "save",
                "op_id": "op-docxml-edit-1",
                "library": lib,
                "id": "PartialDoc.xml",
                "body": edited,
                "expected_sha256": sha0
            }),
            &mut seen,
        );
        assert_eq!(s["ok"], true, "{s}");

        let on_disk = fs::read_to_string(&file).unwrap();
        assert_eq!(on_disk, edited);
        assert!(on_disk.contains("x-future-title=\"v2\""));
        assert!(on_disk.contains("x-future-h1=\"keep\""));
        assert!(on_disk.contains("x-future-p='{\"a\":1}'"));
        assert!(on_disk.contains("<x-future-block version=\"9\">{\"a\":1}</x-future-block>"));
        assert!(on_disk.contains("Edited paragraph text"));

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn board_all_elements_fixture_and_unknown_fields_round_trip_losslessly() {
        let lib = temp_lib("board-fixture");
        let fixture = include_str!(
            "/tmp/quiet-m0/quiet/crates/core/tests/fixtures/board/all-elements.excalidraw"
        );
        let file = lib.join("Canvas.excalidraw");
        fs::write(&file, fixture).unwrap();
        let orig_sha = sha256_hex(fixture.as_bytes());

        let mut seen = HashSet::new();
        let r = send(
            serde_json::json!({
                "op": "read",
                "library": lib,
                "id": "Canvas.excalidraw"
            }),
            &mut seen,
        );
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["kind"], "board");
        assert_eq!(r["sha256"], orig_sha);
        assert_eq!(r["body"].as_str().unwrap(), fixture);

        let s = send(
            serde_json::json!({
                "op": "save",
                "op_id": "op-board-rt-1",
                "library": lib,
                "id": "Canvas.excalidraw",
                "body": r["body"],
                "expected_sha256": orig_sha
            }),
            &mut seen,
        );
        assert_eq!(s["ok"], true, "{s}");
        assert_eq!(s["sha256"], orig_sha);
        assert_eq!(fs::read(&file).unwrap(), fixture.as_bytes());

        // Inject unknown fields at root, appState, element, and files levels.
        let mut parsed: serde_json::Value = serde_json::from_str(fixture).unwrap();
        parsed["x-future-field"] = serde_json::json!({"a": 1});
        parsed["appState"]["x-future-app"] = serde_json::json!({"zoom": 2});
        parsed["elements"][0]["x-future-el"] = serde_json::json!("keep-me");
        parsed["files"]["unreferenced-future-file"] = serde_json::json!({
            "id": "unreferenced-future-file",
            "mimeType": "image/png",
            "path": ".assets/future.png",
            "created": 123456,
            "x-file-ext": true
        });
        let ext_json = format!("{}\n", serde_json::to_string_pretty(&parsed).unwrap());
        fs::write(&file, &ext_json).unwrap();
        let ext_sha = sha256_hex(ext_json.as_bytes());

        let r2 = send(
            serde_json::json!({
                "op": "read",
                "library": lib,
                "id": "Canvas.excalidraw"
            }),
            &mut seen,
        );
        assert_eq!(r2["ok"], true, "{r2}");
        assert_eq!(r2["sha256"], ext_sha);

        let s2 = send(
            serde_json::json!({
                "op": "save",
                "op_id": "op-board-ext-1",
                "library": lib,
                "id": "Canvas.excalidraw",
                "body": r2["body"],
                "expected_sha256": ext_sha
            }),
            &mut seen,
        );
        assert_eq!(s2["ok"], true, "{s2}");
        assert_eq!(s2["sha256"], ext_sha);
        let disk_after: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(disk_after["x-future-field"], serde_json::json!({"a": 1}));
        assert_eq!(
            disk_after["appState"]["x-future-app"],
            serde_json::json!({"zoom": 2})
        );
        assert_eq!(disk_after["elements"][0]["x-future-el"], "keep-me");
        assert_eq!(
            disk_after["files"]["unreferenced-future-file"]["x-file-ext"],
            true
        );

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn unsupported_constructs_and_malformed_payloads_fail_without_touching_disk() {
        let lib = temp_lib("unsupported");
        let xml_file = lib.join("Safe.xml");
        let xml_orig = "<title>Safe</title>\n<p>Keep intact</p>\n";
        fs::write(&xml_file, xml_orig).unwrap();
        let xml_sha = sha256_hex(xml_orig.as_bytes());

        let board_file = lib.join("SafeBoard.excalidraw");
        let board_orig = whiteboard::Board::default().file_json();
        fs::write(&board_file, &board_orig).unwrap();
        let board_sha = sha256_hex(board_orig.as_bytes());

        let mut seen = HashSet::new();

        // 1. DocxXML with DOCTYPE/ENTITY -> UNSUPPORTED_CONSTRUCT
        let e1 = send(
            serde_json::json!({
                "op": "save",
                "op_id": "op-err-doctype",
                "library": lib,
                "id": "Safe.xml",
                "body": "<!DOCTYPE doc [<!ENTITY x \"y\">]>\n<title>Safe</title>\n<p>&x;</p>\n",
                "expected_sha256": xml_sha
            }),
            &mut seen,
        );
        assert_eq!(e1["ok"], false, "{e1}");
        assert_eq!(e1["code"], "UNSUPPORTED_CONSTRUCT");

        // 2. DocxXML with malformed unclosed tag -> INVALID_FORMAT
        let e2 = send(
            serde_json::json!({
                "op": "save",
                "op_id": "op-err-unclosed",
                "library": lib,
                "id": "Safe.xml",
                "body": "<title>Safe</title>\n<p>unclosed",
                "expected_sha256": xml_sha
            }),
            &mut seen,
        );
        assert_eq!(e2["ok"], false, "{e2}");
        assert_eq!(e2["code"], "INVALID_FORMAT");

        // 3. DocxXML with plain Markdown instead of XML -> INVALID_FORMAT (never silently degrade)
        let e3 = send(
            serde_json::json!({
                "op": "save",
                "op_id": "op-err-md-to-xml",
                "library": lib,
                "id": "Safe.xml",
                "body": "# Just markdown",
                "expected_sha256": xml_sha
            }),
            &mut seen,
        );
        assert_eq!(e3["ok"], false, "{e3}");
        assert_eq!(e3["code"], "INVALID_FORMAT");

        // 4. Board with unsupported element type -> UNSUPPORTED_CONSTRUCT
        let e4 = send(
            serde_json::json!({
                "op": "save",
                "op_id": "op-err-board-el",
                "library": lib,
                "id": "SafeBoard.excalidraw",
                "body": r#"{"type":"excalidraw","version":2,"elements":[{"id":"u1","type":"future-3d-mesh","x":0,"y":0}],"appState":{},"files":{}}"#,
                "expected_sha256": board_sha
            }),
            &mut seen,
        );
        assert_eq!(e4["ok"], false, "{e4}");
        assert_eq!(e4["code"], "UNSUPPORTED_CONSTRUCT");

        // 5. Board with unsupported version 99 -> UNSUPPORTED_CONSTRUCT
        let e5 = send(
            serde_json::json!({
                "op": "save",
                "op_id": "op-err-board-ver",
                "library": lib,
                "id": "SafeBoard.excalidraw",
                "body": r#"{"type":"excalidraw","version":99,"elements":[],"appState":{},"files":{}}"#,
                "expected_sha256": board_sha
            }),
            &mut seen,
        );
        assert_eq!(e5["ok"], false, "{e5}");
        assert_eq!(e5["code"], "UNSUPPORTED_CONSTRUCT");

        // 6. Board with excalidrawlib -> UNSUPPORTED_CONSTRUCT
        let e6 = send(
            serde_json::json!({
                "op": "save",
                "op_id": "op-err-board-lib",
                "library": lib,
                "id": "SafeBoard.excalidraw",
                "body": r#"{"type":"excalidrawlib","version":2,"libraryItems":[]}"#,
                "expected_sha256": board_sha
            }),
            &mut seen,
        );
        assert_eq!(e6["ok"], false, "{e6}");
        assert_eq!(e6["code"], "UNSUPPORTED_CONSTRUCT");

        // Verify neither file changed on disk and no stray journals were left behind.
        assert_eq!(fs::read_to_string(&xml_file).unwrap(), xml_orig);
        assert_eq!(fs::read_to_string(&board_file).unwrap(), board_orig);
        let ops_dir = lib.join(".quiet").join("host-ops");
        let left = if ops_dir.is_dir() {
            fs::read_dir(&ops_dir).unwrap().count()
        } else {
            0
        };
        assert_eq!(left, 0);

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn board_create_and_crash_recovery_preserve_unknown_fields() {
        let lib = temp_lib("board-recover");
        let mut seen = HashSet::new();

        // Create empty board via sidecar.
        let c = send(
            serde_json::json!({
                "op": "create",
                "op_id": "op-create-board-1",
                "library": lib,
                "id": "board-1",
                "kind": "board",
                "title": "ArchDiagram"
            }),
            &mut seen,
        );
        assert_eq!(c["ok"], true, "{c}");
        let board_path = PathBuf::from(c["path"].as_str().unwrap());
        let sha0 = c["sha256"].as_str().unwrap().to_string();

        // Plant a `preparing` save journal with unknown fields and run `recover`.
        let next_body = r##"{
  "type": "excalidraw",
  "version": 2,
  "source": "https://quiet.md",
  "elements": [],
  "appState": {
    "gridSize": 20,
    "gridStep": 5,
    "gridModeEnabled": false,
    "viewBackgroundColor": "#ffffff",
    "x-future-app": true
  },
  "files": {},
  "x-future-field": {
    "a": 1
  }
}
"##;
        let now = now_iso8601_utc();
        let j = OpJournal {
            op_id: "op-rec-board-1".to_string(),
            doc_id: "board-1".to_string(),
            kind: "board".to_string(),
            expected_sha256: Some(sha0),
            payload_sha256: sha256_hex(next_body.as_bytes()),
            planned_path: board_path.to_string_lossy().into_owned(),
            state: JournalState::Preparing,
            started_at: now.clone(),
            updated_at: now,
            op: Some("save".to_string()),
            title: Some("ArchDiagram".to_string()),
            body: Some(next_body.to_string()),
            raw_body_sha256: Some(sha256_hex(next_body.as_bytes())),
            source_path: Some(board_path.to_string_lossy().into_owned()),
            source_rel: Some("ArchDiagram.excalidraw".to_string()),
            planned_rel: Some("ArchDiagram.excalidraw".to_string()),
            target_parent: None,
            actual_path: None,
            quiet_id: None,
            file_moves: None,
            dir_moves: None,
            rewritten_docs: None,
            asset: Default::default(),
            duplicate: Default::default(),
        };
        save_journal_atomic(&lib, &j).unwrap();
        assert!(journal_path(&lib, "op-rec-board-1").exists());

        let rec = send(
            serde_json::json!({
                "op": "recover",
                "library": lib
            }),
            &mut seen,
        );
        assert_eq!(rec["ok"], true, "{rec}");
        assert_eq!(rec["recovered"], 1);
        assert_eq!(fs::read_to_string(&board_path).unwrap(), next_body);
        assert!(!journal_path(&lib, "op-rec-board-1").exists());

        let _ = fs::remove_dir_all(&lib);
    }
}
