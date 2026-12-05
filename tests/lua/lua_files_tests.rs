//! `solidb.upload` / `file_info` / `file_read` / `file_list` / `file_delete`,
//! `solidb.image_process` and `response.file`: what a script stores in the
//! `_files` blob collection, what it reads back, and what it is refused.

use crate::support::{Env, DB};
use base64::Engine as _;
use serde_json::{json, Value};
use solidb::scripting::ScriptUser;
use std::io::Cursor;

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// An 8x4 RGB PNG with a horizontal gradient, base64-encoded.
fn png_b64(w: u32, h: u32) -> String {
    let img = image::RgbImage::from_fn(w, h, |x, y| {
        image::Rgb([(x * 30) as u8, (y * 60) as u8, 128])
    });
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    B64.encode(out.into_inner())
}

fn decode_dims(b64: &str) -> (u32, u32) {
    use image::GenericImageView;
    let bytes = B64.decode(b64).expect("base64 output");
    let img = image::load_from_memory(&bytes).expect("decodable image");
    img.dimensions()
}

#[tokio::test]
async fn upload_png_then_info_read_list_delete() {
    let env = Env::new();
    let png = png_b64(8, 4);
    let out = env
        .run_with(
            r#"
            local f = solidb.upload(request.body.png, { filename = "My Photo!.PNG", directory = "albums/2026" })
            local info = solidb.file_info(f.key)
            local again = solidb.file_read(f.key)
            local in_dir = solidb.file_list({ directory = "albums/2026" })
            local other_dir = solidb.file_list({ directory = "nowhere" })
            local all = solidb.file_list()
            local deleted = solidb.file_delete(f.key)
            local deleted_twice = solidb.file_delete(f.key)
            local ok_after, err_after = pcall(solidb.file_info, f.key)
            local read_ok = pcall(solidb.file_read, f.key)
            return {
                key_len = #f.key, path = f.path, filename = f.filename, size = f.size,
                mime = f.mime_type, chunks = f.chunks,
                info_key_matches = info._key == f.key, info_width = info.width,
                info_height = info.height, info_dir = info.directory, info_mime = info.mime_type,
                info_size = info.size, info_has_id = info._id ~= nil,
                same_bytes = again == request.body.png,
                in_dir = #in_dir, in_dir_name = in_dir[1].filename, in_dir_width = in_dir[1].width,
                other_dir = #other_dir, all = #all,
                deleted = deleted, deleted_twice = deleted_twice,
                info_after_ok = ok_after, info_after_err = tostring(err_after),
                read_after_ok = read_ok,
            }
            "#,
            json!({ "png": png }),
        )
        .await;
    let raw_len = B64.decode(&png).unwrap().len() as u64;
    assert_eq!(out["key_len"], 36);
    assert_eq!(out["filename"], "MyPhoto.PNG");
    assert_eq!(out["path"], "albums/2026/MyPhoto.PNG");
    assert_eq!(out["size"], raw_len);
    assert_eq!(out["mime"], "image/png");
    assert_eq!(out["chunks"], 1);
    assert_eq!(out["info_key_matches"], true);
    assert_eq!(out["info_has_id"], true);
    assert_eq!(
        (out["info_width"].clone(), out["info_height"].clone()),
        (json!(8), json!(4))
    );
    assert_eq!(out["info_dir"], "albums/2026");
    assert_eq!(out["info_mime"], "image/png");
    assert_eq!(out["info_size"], raw_len);
    assert_eq!(out["same_bytes"], true);
    assert_eq!(out["in_dir"], 1);
    assert_eq!(out["in_dir_name"], "MyPhoto.PNG");
    assert_eq!(out["in_dir_width"], 8);
    assert_eq!(out["other_dir"], 0);
    assert_eq!(out["all"], 1);
    assert_eq!(out["deleted"], true);
    assert_eq!(out["deleted_twice"], false);
    assert_eq!(out["info_after_ok"], false);
    assert!(
        out["info_after_err"]
            .as_str()
            .unwrap()
            .contains("file not found"),
        "{out}"
    );
    assert_eq!(out["read_after_ok"], false);
}

#[tokio::test]
async fn upload_names_and_types_come_from_magic_bytes_or_extension() {
    let env = Env::new();
    let out = env
        .run(
            r#"
            -- not valid base64 (space), so stored raw; no filename -> key.bin
            local raw = solidb.upload("hello world")
            -- byte arrays: GIF, JPEG, WEBP (RIFF....WEBP) and PDF magic
            local gif = solidb.upload({ 0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 1, 0 })
            local jpg = solidb.upload({ 0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10 })
            local webp = solidb.upload({ 0x52, 0x49, 0x46, 0x46, 0, 0, 0, 0, 0x57, 0x45, 0x42, 0x50 })
            local pdf = solidb.upload({ 0x25, 0x50, 0x44, 0x46, 0x2D, 0x31 })
            -- unknown magic: the extension decides
            local txt = solidb.upload("plain text body", { filename = "notes.txt" })
            local css = solidb.upload("body {}", { filename = "site.css" })
            local js = solidb.upload("let a", { filename = "app.js" })
            local json_f = solidb.upload("not json", { filename = "data.json" })
            local svg = solidb.upload("svg?", { filename = "logo.svg" })
            local html = solidb.upload("html!", { filename = "index.html" })
            local mp4 = solidb.upload("video?", { filename = "clip.mp4" })
            local zip = solidb.upload("zip?", { filename = "a.zip" })
            local weird = solidb.upload("weird?", { filename = "a.xyz" })
            local listed = solidb.file_list({ limit = 2 })
            local paged = solidb.file_list({ limit = 100, offset = 12 })
            return {
                raw_name_ends_bin = raw.filename:sub(-4) == ".bin", raw_mime = raw.mime_type, raw_size = raw.size,
                gif = gif.mime_type, gif_ext = gif.filename:sub(-4),
                jpg = jpg.mime_type, jpg_ext = jpg.filename:sub(-4),
                webp = webp.mime_type, webp_ext = webp.filename:sub(-5),
                pdf = pdf.mime_type, pdf_ext = pdf.filename:sub(-4),
                txt = txt.mime_type, css = css.mime_type, js = js.mime_type, json = json_f.mime_type,
                svg = svg.mime_type, html = html.mime_type, mp4 = mp4.mime_type, zip = zip.mime_type,
                weird = weird.mime_type,
                listed = #listed, paged = #paged,
            }
            "#,
        )
        .await;
    assert_eq!(out["raw_name_ends_bin"], true, "{out}");
    assert_eq!(out["raw_mime"], "application/octet-stream");
    assert_eq!(out["raw_size"], 11);
    assert_eq!(out["gif"], "image/gif");
    assert_eq!(out["gif_ext"], ".gif");
    assert_eq!(out["jpg"], "image/jpeg");
    assert_eq!(out["jpg_ext"], ".jpg");
    assert_eq!(out["webp"], "image/webp");
    assert_eq!(out["webp_ext"], ".webp");
    assert_eq!(out["pdf"], "application/pdf");
    assert_eq!(out["pdf_ext"], ".pdf");
    assert_eq!(out["txt"], "text/plain");
    assert_eq!(out["css"], "text/css");
    assert_eq!(out["js"], "application/javascript");
    assert_eq!(out["json"], "application/json");
    assert_eq!(out["svg"], "image/svg+xml");
    assert_eq!(out["html"], "text/html");
    assert_eq!(out["mp4"], "video/mp4");
    assert_eq!(out["zip"], "application/zip");
    assert_eq!(out["weird"], "application/octet-stream");
    assert_eq!(out["listed"], 2);
    // 14 files, offset 12: two left.
    assert_eq!(out["paged"], 2);
}

#[tokio::test]
async fn upload_refusals() {
    let env = Env::new();
    let cases: &[(&str, &str)] = &[
        (
            "solidb.upload(42)",
            "data must be a base64 string or byte array",
        ),
        ("solidb.upload('')", "upload: empty data"),
        ("solidb.upload({})", "upload: empty data"),
        (
            "solidb.upload('abc def', { filename = '///' })",
            "upload: invalid filename",
        ),
        (
            "solidb.upload('abc def', { directory = '../etc' })",
            "invalid traversal patterns",
        ),
        (
            "solidb.upload('abc def', { directory = 'a/../../b' })",
            "invalid traversal patterns",
        ),
        (
            "solidb.upload('abc def', { directory = '/abs' })",
            "invalid traversal patterns",
        ),
        (
            "solidb.upload('abc def', { directory = '\\\\..\\\\x' })",
            "invalid traversal patterns",
        ),
    ];
    for (code, want) in cases {
        let err = env.run_err(code).await;
        assert!(err.contains(want), "{code}: wanted {want:?} in {err}");
    }
    // A legitimate double dot inside a name is not a traversal.
    let ok = env
        .run("return solidb.upload('abc def', { filename = 'v1..2.bin', directory = 'a/b/' }).path")
        .await;
    assert_eq!(ok, json!("a/b/v1..2.bin"));
}

#[tokio::test]
async fn files_before_any_upload_and_with_a_document_files_collection() {
    let env = Env::new();
    let out = env
        .run(
            r#"
            local list = solidb.file_list()
            local info_ok, info_err = pcall(solidb.file_info, "nope")
            local read_ok, read_err = pcall(solidb.file_read, "nope")
            return {
                list = #list, info_ok = info_ok, info_err = tostring(info_err),
                read_ok = read_ok, read_err = tostring(read_err),
                deleted = solidb.file_delete("nope"),
            }
            "#,
        )
        .await;
    assert_eq!(out["list"], 0);
    assert_eq!(out["info_ok"], false);
    assert!(out["info_err"]
        .as_str()
        .unwrap()
        .contains("file_info: file not found: nope"));
    assert_eq!(out["read_ok"], false);
    assert!(out["read_err"]
        .as_str()
        .unwrap()
        .contains("file_read: file not found: nope"));
    assert_eq!(out["deleted"], false);

    // `_files` already taken by a document collection: upload refuses it.
    let db = env.storage.get_database(DB).unwrap();
    db.create_collection("_files".to_string(), None).unwrap();
    let err = env.run_err("return solidb.upload('abc def')").await;
    assert!(err.contains("is not a blob collection"), "{err}");
}

#[tokio::test]
async fn image_process_operations() {
    let env = Env::new();
    let png = png_b64(8, 4);
    let ops: &[(&str, (u32, u32), &str)] = &[
        (
            "{ resize = { width = 16, height = 2 } }",
            (16, 2),
            "image/png",
        ),
        ("{ resize = { width = 4 } }", (4, 2), "image/png"),
        ("{ resize = { height = 8 } }", (16, 8), "image/png"),
        ("{ resize = {} }", (8, 4), "image/png"),
        (
            "{ thumbnail = { width = 4, height = 4 } }",
            (4, 2),
            "image/png",
        ),
        ("{ thumbnail = {} }", (100, 50), "image/png"),
        (
            "{ crop = { x = 1, y = 1, width = 3, height = 2 } }",
            (3, 2),
            "image/png",
        ),
        (
            "{ crop = { x = 6, y = 0, width = 5, height = 2 } }",
            (8, 4),
            "image/png",
        ),
        ("{ rotate = 90 }", (4, 8), "image/png"),
        ("{ rotate = 180 }", (8, 4), "image/png"),
        ("{ rotate = 270 }", (4, 8), "image/png"),
        ("{ rotate = 45 }", (8, 4), "image/png"),
        ("{ flip = 'horizontal' }", (8, 4), "image/png"),
        ("{ flip = 'v' }", (8, 4), "image/png"),
        ("{ flip = 'diagonal' }", (8, 4), "image/png"),
        ("{ grayscale = true, blur = 0.5 }", (8, 4), "image/png"),
        ("{ brightness = 250, contrast = 300 }", (8, 4), "image/png"),
        ("{ format = 'jpeg', quality = 50 }", (8, 4), "image/jpeg"),
        ("{ format = 'JPG' }", (8, 4), "image/jpeg"),
        ("{ format = 'webp' }", (8, 4), "image/webp"),
        ("{ format = 'gif' }", (8, 4), "image/gif"),
        ("{ format = 'tiff' }", (8, 4), "image/png"),
    ];
    for (op, (w, h), mime) in ops {
        let code = format!(
            "local r = solidb.image_process(request.body.png, {op})
             return {{ data = r.data, size = r.size, width = r.width, height = r.height, mime = r.mime_type, format = r.format }}"
        );
        let out = env.run_with(&code, json!({ "png": png })).await;
        assert_eq!(
            (
                out["width"].as_u64().unwrap() as u32,
                out["height"].as_u64().unwrap() as u32
            ),
            (*w, *h),
            "{op}"
        );
        assert_eq!(out["mime"], *mime, "{op}");
        let data = out["data"].as_str().unwrap();
        assert_eq!(
            B64.decode(data).unwrap().len() as u64,
            out["size"].as_u64().unwrap()
        );
        assert_eq!(
            decode_dims(data),
            (*w, *h),
            "{op}: encoded image dimensions"
        );
    }
}

#[tokio::test]
async fn image_process_from_a_stored_file_and_its_refusals() {
    let env = Env::new();
    let png = png_b64(6, 3);
    let out = env
        .run_with(
            r#"
            local f = solidb.upload(request.body.png, { filename = "pic.png" })
            local r = solidb.image_process(f.key, { rotate = 90 })
            return { width = r.width, height = r.height, data = r.data }
            "#,
            json!({ "png": png }),
        )
        .await;
    assert_eq!(
        (out["width"].clone(), out["height"].clone()),
        (json!(3), json!(6))
    );
    assert_eq!(decode_dims(out["data"].as_str().unwrap()), (3, 6));

    let not_an_image = B64.encode(b"definitely not an image at all");
    let cases: Vec<(String, &str)> = vec![
        (
            "solidb.image_process(12, {})".into(),
            "data must be a base64 string or file key",
        ),
        (
            "solidb.image_process('***', {})".into(),
            "image_process: invalid data",
        ),
        // UUID-shaped but unknown: falls through to base64, which it is not.
        (
            "solidb.image_process('01234567-89ab-cdef-0123-456789abcdef', {})".into(),
            "image_process: invalid data",
        ),
        (
            format!("solidb.image_process('{not_an_image}', {{}})"),
            "image",
        ),
    ];
    for (code, want) in cases {
        let err = env.run_err(&code).await;
        assert!(err.contains(want), "{code}: wanted {want:?} in {err}");
    }
}

#[tokio::test]
async fn response_file_serves_the_stored_bytes() {
    let env = Env::new();
    let png = png_b64(2, 2);
    let res = env
        .exec_body(
            r#"
            local f = solidb.upload(request.body.png, { filename = "dot.png" })
            return response.file(f.key, 'my "dot".png')
            "#,
            ScriptUser::anonymous(),
            Some(json!({ "png": png })),
        )
        .await
        .expect("response.file");
    assert_eq!(res.status, 200);
    assert_eq!(res.body, Value::Null);
    assert_eq!(
        res.raw_body.as_deref(),
        Some(&B64.decode(&png).unwrap()[..])
    );
    assert_eq!(
        res.headers.get("content-type").map(String::as_str),
        Some("image/png")
    );
    assert_eq!(
        res.headers.get("content-disposition").map(String::as_str),
        Some("attachment; filename=\"my dot.png\"")
    );

    let res = env
        .exec_as(
            r#"
            local f = solidb.upload("abc def", { filename = "x.txt" })
            return response.file(f.key)
            "#,
            ScriptUser::anonymous(),
        )
        .await
        .unwrap();
    assert_eq!(res.raw_body.as_deref(), Some(&b"abc def"[..]));
    assert!(!res.headers.contains_key("content-disposition"));

    let err = env
        .exec_as(
            "return response.file('missing-key')",
            ScriptUser::anonymous(),
        )
        .await
        .unwrap_err();
    assert!(format!("{err:?}").contains("missing-key"), "{err:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_functions_on_the_pooled_engine() {
    let env = Env::new();
    // Deterministic result: the same on both engines and on the second
    // (already-bound) pooled run.
    let out = env
        .run_both(
            "files",
            r#"
            local f = solidb.upload("pooled bytes", { filename = "p.txt", directory = "pool" })
            local back = solidb.file_read(f.key)
            local ok = solidb.file_delete(f.key)
            return { back = back, ok = ok, mime = f.mime_type, path = f.path }
            "#,
        )
        .await;
    assert_eq!(out["ok"], true);
    assert_eq!(out["mime"], "text/plain");
    assert_eq!(out["path"], "pool/p.txt");
    assert_eq!(
        B64.decode(out["back"].as_str().unwrap()).unwrap(),
        b"pooled bytes"
    );
}
