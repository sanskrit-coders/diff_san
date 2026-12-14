use std::fs;
use std::path::Path;
use std::process::Command;

use doc_curation::sanskrit::accent::reconciler;
use md_curation::content_processor::details::common as details_common;
use serde_json::{json, Value};

use crate::review::{
    compute_file_summaries, extract_feedback_inner, fallback_match_pp_index,
    format_feedback_comment, insert_feedback_for_item, join_hyphenated_deva, load_review_state,
    norm_str, resolve_goldendict_lookup, save_review_state, scan_directory,
};
use crate::server::{create_router, discover_vedah_dirs, load_rendered_html, suggest_dirs, SessionStore};

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .expect("git command");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn init_git_repo(repo_dir: &Path) {
    fs::create_dir_all(repo_dir).unwrap();
    git(repo_dir, &["init"]);
    git(repo_dir, &["config", "user.name", "Test Reviewer"]);
    git(repo_dir, &["config", "user.email", "reviewer@example.org"]);
}

async fn spawn_test_server(store: std::sync::Arc<SessionStore>) -> String {
    let app = create_router(store);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{}", addr)
}

async fn http_get_json(base: &str, path: &str) -> Value {
    let client = reqwest::Client::new();
    let resp = client.get(format!("{}{}", base, path)).send().await.unwrap();
    assert!(resp.status().is_success(), "GET {} failed: {}", path, resp.status());
    resp.json::<Value>().await.unwrap()
}

async fn http_post_json(base: &str, path: &str, body: Value) -> (u16, Value) {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}{}", base, path))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let val = resp.json::<Value>().await.unwrap();
    (status, val)
}

#[test]
fn test_feedback_comment_formatting_and_extraction() {
    assert_eq!(format_feedback_comment(""), "");
    assert_eq!(format_feedback_comment("   "), "");
    assert_eq!(format_feedback_comment("Are you sure?"), "+++(Are you sure?!!)+++");
    assert_eq!(format_feedback_comment("Are you sure?!!"), "+++(Are you sure?!!)+++");
    assert_eq!(
        format_feedback_comment("+++(Are you sure?!!)+++"),
        "+++(Are you sure?!!)+++"
    );
    assert_eq!(format_feedback_comment("Check (MW)"), "+++(Check (MW)!!)+++");
    assert_eq!(
        extract_feedback_inner(" +++(Are you sure?!!)+++"),
        "Are you sure?!!"
    );
    assert_eq!(
        extract_feedback_inner(" +++(Check (MW)!!)+++"),
        "Check (MW)!!"
    );
}

#[test]
fn test_join_hyphenated_deva_and_goldendict() {
    assert_eq!(join_hyphenated_deva("आचार्य-अधी᳓नः"), "आचार्याधीनः");
    let gd = resolve_goldendict_lookup("- स्वाहा᳓ → **स्वा᳓हा** (*TS*-0/10)", "");
    assert_eq!(gd["word"].as_str().unwrap(), "स्वाहा");
    assert_eq!(gd["primary"].as_str().unwrap(), "स्वाहा");
    if Path::new(crate::review::DEFAULT_VIDYUT_KOSHA_DIR).is_dir() {
        let gd2 = resolve_goldendict_lookup("- अरण्येन (*TS*-1)", "");
        assert_eq!(gd2["pratipadika"].as_str().unwrap(), "अरण्य");
        let gd3 = resolve_goldendict_lookup("- भवति (*TS*-1)", "");
        assert!(gd3["alternatives"].as_array().unwrap().iter().any(|v| v == "भू"));
    }
}

#[test]
fn test_scan_inline_context_window_and_feedback_insertion() {
    let tmp = tempfile::tempdir().unwrap();
    let tmp_path = tmp.path();
    let cache_dir = tmp_path.join("cache").to_string_lossy().to_string();
    let content_dir = tmp_path
        .join("vedAH_yajuH/content/maitrAyaNIyam/saMhitA/sarva-prastutiH");
    fs::create_dir_all(&content_dir).unwrap();
    let md_file = content_dir.join("01.md");
    let aranya_pp = "- अ᳓रण्या → **अर᳓ण्या** (*TS*-0/2, *RV*-0/6, *TB*-0/1, *AV*-0/1, *SB-M*-0/14, *SB-K*-0/11, *MS*-0/2, प्रातिपदिकम् अर᳓णि/अर᳓णी (*MW*))";
    let md_content = format!(
        "+++\ntitle = \"01\"\n+++\n\n## मन्त्रः १\n\n<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\nइमा᳓म् **[[अ᳓रण्या|अर᳓ण्या]]** ते᳓जसा\n\n</details>\n\n<details><summary>पद-पाठः (यान्त्रिकः - 1/5 व्यत्यस्त-स्वराः)</summary>\n\n- इमा᳓म् (*TS*-14, *RV*-20)\n- ते᳓जसा (*TS*-5, *RV*-3)\n{}\n- देवाः᳓ (*TS*-40, *RV*-60)\n- नमः᳓ (*TS*-99, *RV*-80)\n\n</details>\n",
        aranya_pp
    );
    fs::write(&md_file, &md_content).unwrap();

    let mut scan = scan_directory(&content_dir.to_string_lossy()).unwrap();
    assert_eq!(scan.items.len(), 1);
    {
        let item = &scan.items[0];
        assert_eq!(item.kind, "both");
        assert_eq!(item.vp_sug_old, "अ᳓रण्या");
        assert_eq!(item.vp_sug_new, "अर᳓ण्या");
        assert_eq!(item.vp_highlight_ranges.len(), 1);
        let (s, e) = item.vp_highlight_ranges[0];
        let u16s: Vec<u16> = item.vp_raw_body.encode_utf16().collect();
        let sliced = String::from_utf16(&u16s[s..e]).unwrap();
        assert!(sliced.contains("[[अ᳓रण्या|अर᳓ण्या]]"));

        let d0 = item.to_json(0, "pending", &scan.file_statuses, None);
        assert_eq!(d0["pp_context_before"].as_array().unwrap().len(), 0);
        assert_eq!(d0["pp_target_line"], aranya_pp);
        assert_eq!(d0["pp_context_after"].as_array().unwrap().len(), 0);

        let d1 = item.to_json(1, "pending", &scan.file_statuses, None);
        assert_eq!(d1["pp_context_before"], json!(["- ते᳓जसा (*TS*-5, *RV*-3)"]));
        assert_eq!(d1["pp_context_after"], json!(["- देवाः᳓ (*TS*-40, *RV*-60)"]));

        let d3 = item.to_json(3, "pending", &scan.file_statuses, None);
        assert_eq!(d3["pp_context_before"].as_array().unwrap().len(), 2);
        assert_eq!(d3["pp_context_after"].as_array().unwrap().len(), 2);
    }

    let cdir_str = content_dir.to_string_lossy().to_string();
    let res = insert_feedback_for_item(
        &mut scan.items,
        0,
        "Are you sure?",
        "auto",
        true,
        &scan.hugo_base_dir,
        Some(&cdir_str),
    )
    .unwrap();
    let expected_line = format!("{} +++(Are you sure?!!)+++", aranya_pp);
    assert_eq!(res["pp_target_line"], expected_line);
    assert_eq!(scan.items[0].existing_feedback, "Are you sure?!!");
    let disk1 = fs::read_to_string(&md_file).unwrap();
    assert!(disk1.contains(&expected_line));

    let pp_blocks: Vec<_> =
        details_common::parse_details(&disk1, None, false, false, true, true)
            .unwrap()
            .into_iter()
            .filter(|b| b.title.starts_with("पद-पाठः"))
            .collect();
    assert_eq!(pp_blocks.len(), 1);
    let parsed = reconciler::parse_padapatha_items(&pp_blocks[0].body);
    assert_eq!(parsed.len(), 5);
    assert!(parsed[2].vyat && parsed[2].ar == "अ᳓रण्या" && parsed[2].r#ref == "अर᳓ण्या");

    insert_feedback_for_item(
        &mut scan.items,
        0,
        "Check RV accent too!!",
        "auto",
        true,
        &scan.hugo_base_dir,
        Some(&cdir_str),
    )
    .unwrap();
    let disk2 = fs::read_to_string(&md_file).unwrap();
    assert!(disk2.contains(&format!("{} +++(Check RV accent too!!)+++", aranya_pp)));
    assert!(!disk2.contains("Are you sure"));

    insert_feedback_for_item(
        &mut scan.items,
        0,
        "",
        "auto",
        true,
        &scan.hugo_base_dir,
        Some(&cdir_str),
    )
    .unwrap();
    let disk3 = fs::read_to_string(&md_file).unwrap();
    assert!(!disk3.split("</summary>").nth(2).unwrap().contains("+++"));
    assert!(disk3.contains(&format!("{}\n", aranya_pp)));

    let mut st = load_review_state(&cdir_str, &cache_dir);
    st.decisions
        .insert(scan.items[0].item_id.clone(), "accept".to_string());
    save_review_state(&cdir_str, &st, &cache_dir);
    let reloaded = load_review_state(&cdir_str, &cache_dir);
    assert_eq!(reloaded.decisions[&scan.items[0].item_id], "accept");
}

#[test]
fn test_split_static_nested_js_include_dedup_and_prefill_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let tmp_path = tmp.path();
    let site = tmp_path.join("vedAH_yajuH");
    let static_vp = site.join("static/ek/vishvAsa-prastutiH");
    let static_tk = site.join("static/ek/sarvASh_TIkAH");
    let content_dir = site.join("content/ek");
    let cross_tk_dir = tmp_path.join("vedAH/static/av/sarvASh_TIkAH");
    fs::create_dir_all(&static_vp).unwrap();
    fs::create_dir_all(&static_tk).unwrap();
    fs::create_dir_all(&content_dir).unwrap();
    fs::create_dir_all(&cross_tk_dir).unwrap();

    let vp_file = static_vp.join("01.md");
    let tk_file = static_tk.join("01.md");
    fs::write(&vp_file, "अ᳓ग्नये **[[स्वाहा᳓|स्वा᳓हा]]**\n").unwrap();
    fs::write(
        &tk_file,
        "<details open><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n- अ᳓ग्नये (*TS*-5)\n- स्वाहा᳓ → **स्वा᳓हा** (*TS*-0/10, *RV*-0/8)\n\n</details>\n",
    )
    .unwrap();

    fs::write(static_vp.join("00_hist.md"), "स᳓रस्-वते᳓ ऽनु मन्यस्व।\n").unwrap();
    fs::write(
        static_tk.join("00_hist.md"),
        "<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n- स᳓रस्-व᳓ते → **स᳓रस्-वते** (*TS*-5)\n\n</details>\n",
    )
    .unwrap();

    fs::write(static_vp.join("02_clean.md"), "या᳓ **दे᳓वी**\n").unwrap();
    fs::write(
        static_tk.join("02_clean.md"),
        "<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n- याः᳓ (*RV*-5)\n- दे᳓वी (*RV*-5)\n\n</details>\n",
    )
    .unwrap();
    let comp_vp = static_vp.join("99_comp.md");
    fs::write(
        &comp_vp,
        "<div class=\"js_include\" url=\"/vedAH_yajuH/ek/vishvAsa-prastutiH/01.md\" open>\nअ᳓ग्नये **[[स्वाहा᳓|स्वा᳓हा]]**\n</div>\n<div class=\"js_include\" url=\"/vedAH_yajuH/ek/vishvAsa-prastutiH/02_clean.md\" open>\nया᳓ [[दे᳓वी|देवी᳓]]\n</div>\n",
    )
    .unwrap();

    let cross_vp = static_vp.join("03_cross.md");
    let cross_tk = cross_tk_dir.join("26_cross.md");
    fs::write(&cross_vp, "कृत्या᳓ [[व्यज्यते|व्य᳙ज्यते]] ।\n").unwrap();
    fs::write(
        &cross_tk,
        "<details><summary>Whitney</summary>\n\n##### Notes\nCross note\n</details>\n\n<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n- कृत्या᳓ (*RV*-2)\n- वि → **वि᳓** (*RV*-952)\n- अज्यते (*MS*-1)\n\n</details>\n",
    )
    .unwrap();

    let host_prefilled = content_dir.join("host_prefilled.md");
    let host_unfilled = content_dir.join("host_unfilled.md");
    fs::write(
        &host_prefilled,
        "<div class=\"js_include\" url=\"/vedAH_yajuH/ek/prose.md\">\n<div class=\"js_include\" url=\"/vedAH_yajuH/ek/vishvAsa-prastutiH/01.md\" open>\n<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\nअ᳓ग्नये **[[स्वाहा᳓|स्वा᳓हा]]**\n\n</details>\n</div>\n<div class=\"js_include\" url=\"/vedAH_yajuH/ek/sarvASh_TIkAH/01.md\">\n<details open><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n- अ᳓ग्नये (*TS*-5)\n- स्वाहा᳓ → **स्वा᳓हा** (*TS*-0/10, *RV*-0/8)\n\n</details>\n</div>\n</div>\n<div class=\"js_include\" url=\"/vedAH_yajuH/ek/vishvAsa-prastutiH/03_cross.md\" open></div>\n<div class=\"js_include\" url=\"/vedAH/av/sarvASh_TIkAH/26_cross.md\">\n<details><summary>Whitney</summary>\n\n##### Notes\nCross note\n</details>\n\n<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n- कृत्या᳓ (*RV*-2)\n- वि → **वि᳓** (*RV*-952)\n- अज्यते (*MS*-1)\n\n</details>\n</div>\n",
    )
    .unwrap();
    fs::write(
        &host_unfilled,
        "<div class=\"js_include\" url=\"/vedAH_yajuH/ek/vishvAsa-prastutiH/01.md\" open></div>\n<div class=\"js_include\" url=\"/vedAH_yajuH/ek/sarvASh_TIkAH/01.md\"></div>\n",
    )
    .unwrap();

    let mut static_scan = scan_directory(&site.join("static/ek").to_string_lossy()).unwrap();
    assert_eq!(static_scan.items.len(), 2);
    let idx01 = static_scan
        .items
        .iter()
        .position(|x| x.vp_file.as_deref().unwrap_or("").ends_with("01.md"))
        .unwrap();
    let idx03 = static_scan
        .items
        .iter()
        .position(|x| x.vp_file.as_deref().unwrap_or("").ends_with("03_cross.md"))
        .unwrap();
    assert!(static_scan.items[idx01].relevant_files.contains(&norm_str(&vp_file.to_string_lossy())));
    assert!(static_scan.items[idx01].relevant_files.contains(&norm_str(&tk_file.to_string_lossy())));
    assert!(static_scan.items[idx01].host_files.contains(&norm_str(&comp_vp.to_string_lossy())));
    assert_eq!(static_scan.items[idx03].kind, "both");
    assert_eq!(
        static_scan.items[idx03].pp_file.as_deref(),
        Some(norm_str(&cross_tk.to_string_lossy()).as_str())
    );
    assert!(static_scan.items[idx03].pp_line_core.contains("वि᳓"));

    let hb = tmp_path.to_string_lossy().to_string();
    let d01 = static_scan.items[idx01].to_json(3, "pending", &static_scan.file_statuses, Some(&hb));
    assert_eq!(d01["rel_path"], "vedAH_yajuH/static/ek/vishvAsa-prastutiH/01.md");
    assert_eq!(d01["pp_rel"], "vedAH_yajuH/static/ek/sarvASh_TIkAH/01.md");
    let sums = compute_file_summaries(&mut static_scan, &Default::default());
    assert!(sums.iter().all(|s| {
        let rd = s["rel_display"].as_str().unwrap_or("");
        rd.starts_with("vedAH_yajuH/") || rd.starts_with("vedAH/")
    }));

    let mut content_scan = scan_directory(&content_dir.to_string_lossy()).unwrap();
    assert_eq!(content_scan.items.len(), 2);
    let c01 = content_scan
        .items
        .iter()
        .position(|x| x.vp_file.as_deref().unwrap_or("").ends_with("01.md"))
        .unwrap();
    assert_eq!(
        content_scan.items[c01].pp_file.as_deref(),
        Some(norm_str(&tk_file.to_string_lossy()).as_str())
    );
    assert!(content_scan.items[c01]
        .host_files
        .contains(&norm_str(&host_prefilled.to_string_lossy())));
    assert!(content_scan.items[c01]
        .host_files
        .contains(&norm_str(&host_unfilled.to_string_lossy())));

    let cdir_s = content_dir.to_string_lossy().to_string();
    let res = insert_feedback_for_item(
        &mut content_scan.items,
        c01,
        "Confirm svara here",
        "auto",
        true,
        &hb,
        Some(&cdir_s),
    )
    .unwrap();
    let edited: Vec<String> = res["edited_files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let refreshed: Vec<String> = res["refreshed_hosts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(edited.contains(&norm_str(&tk_file.to_string_lossy())));
    assert!(refreshed.contains(&norm_str(&host_prefilled.to_string_lossy())));
    assert!(fs::read_to_string(&tk_file).unwrap().contains("+++(Confirm svara here!!)+++"));
    assert!(fs::read_to_string(&host_prefilled).unwrap().contains("+++(Confirm svara here!!)+++"));
    let unf_txt = fs::read_to_string(&host_unfilled).unwrap();
    assert!(unf_txt.contains("url=") && !unf_txt.contains("+++"));
}

#[test]
fn test_sandhi_compound_fallback_alignment() {
    let pp_items = vec![
        reconciler::PadapathaItem { ar: "अ᳓पः".into(), r#ref: "अपः᳓".into(), prov: "".into(), vyat: true, solid: true },
        reconciler::PadapathaItem { ar: "अशान".into(), r#ref: "अशान".into(), prov: "".into(), vyat: false, solid: true },
        reconciler::PadapathaItem { ar: "आचार्य-अधी᳓नः".into(), r#ref: "आचार्य-अधी᳓नः".into(), prov: "".into(), vyat: false, solid: true },
        reconciler::PadapathaItem { ar: "वि".into(), r#ref: "वि᳓".into(), prov: "".into(), vyat: true, solid: true },
        reconciler::PadapathaItem { ar: "अज्यते".into(), r#ref: "अज्यते".into(), prov: "".into(), vyat: false, solid: true },
    ];
    assert_eq!(fallback_match_pp_index("अ᳓पोऽशान", "अपो᳙ऽशान", &pp_items), Some(0));
    assert_eq!(fallback_match_pp_index("आचार्याधीनो᳓", "आचार्याधी᳓नो", &pp_items), Some(2));
    assert_eq!(fallback_match_pp_index("व्यज्यते", "व्य᳙ज्यते", &pp_items), Some(3));
}

#[tokio::test]
async fn test_vp_only_feedback_fallback_and_scoped_git_commit_via_http() {
    let tmp = tempfile::tempdir().unwrap();
    let tmp_path = tmp.path();
    let repo = tmp_path.join("vedAH_yajuH");
    init_git_repo(&repo);
    let content_dir = repo.join("content/kAThakam/saMhitA/sarva-prastutiH");
    fs::create_dir_all(&content_dir).unwrap();

    let accepted_file = content_dir.join("01_accepted.md");
    let vp_only_file = content_dir.join("02_vp_only.md");
    let unrelated_dirty = repo.join("content/unrelated_dirty.md");
    let unrelated_staged = repo.join("content/unrelated_staged.md");
    let untracked_new = content_dir.join("03_untracked_new.md");

    fs::write(&accepted_file, "# initial\n").unwrap();
    fs::write(&vp_only_file, "# initial\n").unwrap();
    fs::write(&unrelated_dirty, "clean\n").unwrap();
    fs::write(&unrelated_staged, "clean\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "initial corpus"]);

    fs::write(&unrelated_staged, "concurrent staged edit\n").unwrap();
    git(&repo, &["add", "content/unrelated_staged.md"]);
    fs::write(&unrelated_dirty, "concurrent unstaged edit\n").unwrap();

    fs::write(
        &accepted_file,
        "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\nअ᳓ग्निम् **[[ई᳓ळे|ईळे᳓]]**\n\n</details>\n\n<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n- ई᳓ळे → **ईळे᳓** (*RV*-0/5)\n\n</details>\n",
    ).unwrap();
    fs::write(
        &vp_only_file,
        "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\nस᳓मिधा **[[अ᳓ग्निम्|अग्नि᳓म्]]**\n\n</details>\n",
    ).unwrap();
    fs::write(
        &untracked_new,
        "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\nइ᳓डया **[[पदे᳓|प᳓दे]]**\n\n</details>\n\n<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n- पदे᳓ → **प᳓दे** (*RV*-0/3)\n\n</details>\n",
    ).unwrap();

    let store = SessionStore::new(
        Some(&content_dir.to_string_lossy()),
        2,
        Some(&tmp_path.join("cache").to_string_lossy()),
    )
    .unwrap();
    let base = spawn_test_server(store).await;

    let ved_root = tmp_path.join("vishvAsa_root");
    for rel in ["vedAH_Rk/static", "vedAH_Rk/content", "vedAH_yajuH/static", "other_repo/static"] {
        fs::create_dir_all(ved_root.join(rel)).unwrap();
    }
    let discovered = discover_vedah_dirs(Some(&ved_root));
    assert_eq!(
        discovered,
        vec![
            ved_root.join("vedAH_Rk/static").to_string_lossy().to_string(),
            ved_root.join("vedAH_Rk/content").to_string_lossy().to_string(),
            ved_root.join("vedAH_yajuH/static").to_string_lossy().to_string(),
        ]
    );
    let sub_a = ved_root.join("vedAH_yajuH/static/taittirIyam");
    fs::create_dir_all(&sub_a).unwrap();
    assert!(suggest_dirs(&ved_root.join("vedAH_yajuH/static").to_string_lossy(), Some(&ved_root), 30)
        .contains(&sub_a.to_string_lossy().to_string()));
    assert!(suggest_dirs("rk stat", Some(&ved_root), 30)
        .contains(&ved_root.join("vedAH_Rk/static").to_string_lossy().to_string()));

    let presets = http_get_json(&base, "/api/presets").await;
    assert_eq!(presets["default_n"], 2);
    assert_eq!(presets["app"], "pada_svara");

    let items_resp = http_get_json(&base, "/api/items?n_context=2&page_size=50").await;
    assert_eq!(items_resp["filtered_total"], 3);
    let mut id_by_name = std::collections::HashMap::new();
    for it in items_resp["items"].as_array().unwrap() {
        let df = it["display_file"].as_str().unwrap();
        let name = Path::new(df).file_name().unwrap().to_string_lossy().to_string();
        id_by_name.insert(name, it["item_id"].as_str().unwrap().to_string());
    }

    let (st1, sub1) = http_post_json(
        &base,
        "/api/submit",
        json!({"item_id": id_by_name["01_accepted.md"], "decision": "accept"}),
    )
    .await;
    assert_eq!(st1, 200);
    assert_eq!(sub1["decision"], "accept");
    let (_, sub2) = http_post_json(
        &base,
        "/api/submit",
        json!({"item_id": id_by_name["03_untracked_new.md"], "decision": "accept"}),
    )
    .await;
    assert!(fs::read_to_string(&accepted_file).unwrap().contains("अ᳓ग्निम् **ईळे᳓**"));
    assert!(fs::read_to_string(&accepted_file).unwrap().contains("- ई᳓ळे → **ईळे᳓** (*RV*-0/5)"));
    assert!(fs::read_to_string(&untracked_new).unwrap().contains("इ᳓डया **प᳓दे**"));

    let marked: Vec<String> = sub2["summary"]["marked_files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(marked.contains(&accepted_file.to_string_lossy().to_string()));
    assert!(marked.contains(&untracked_new.to_string_lossy().to_string()));
    assert!(!marked.contains(&vp_only_file.to_string_lossy().to_string()));

    let (_, sub_vp) = http_post_json(
        &base,
        "/api/submit",
        json!({
            "item_id": id_by_name["02_vp_only.md"],
            "decision": "reject",
            "feedback_text": "Verify udātta shift",
        }),
    )
    .await;
    assert_eq!(sub_vp["decision"], "reject");
    assert_eq!(sub_vp["existing_feedback"], "Verify udātta shift!!");
    let vp_txt = fs::read_to_string(&vp_only_file).unwrap();
    assert!(vp_txt.contains("**अ᳓ग्निम्**") && !vp_txt.contains("[[अ᳓ग्निम्|अग्नि᳓म्]]"));
    assert!(vp_txt.contains("+++(Verify udātta shift!!)+++"));

    assert_eq!(http_get_json(&base, "/api/items?status_filter=accept").await["filtered_total"], 2);
    assert_eq!(http_get_json(&base, "/api/items?status_filter=reject").await["filtered_total"], 1);
    assert_eq!(http_get_json(&base, "/api/items?status_filter=has_feedback").await["filtered_total"], 1);
    assert_eq!(http_get_json(&base, "/api/items?status_filter=pending").await["filtered_total"], 0);

    let (cst, commit_resp) = http_post_json(
        &base,
        "/api/commit",
        json!({"file_paths": marked, "commit_message": "Accept verified accent suggestions"}),
    )
    .await;
    assert_eq!(cst, 200);
    assert_eq!(commit_resp["results"].as_array().unwrap().len(), 1);
    assert_eq!(commit_resp["results"][0]["preserved_pre_staged"], 1);
    assert_eq!(git(&repo, &["diff", "--cached", "--name-only"]).trim(), "content/unrelated_staged.md");

    let bare_remote = tmp_path.join("remote.git");
    git(tmp_path, &["init", "--bare", &bare_remote.to_string_lossy()]);
    let branch_name = git(&repo, &["branch", "--show-current"]).trim().to_string();
    git(&repo, &["remote", "add", "origin", &bare_remote.to_string_lossy()]);
    git(&repo, &["push", "-u", "origin", &branch_name]);

    fs::write(&vp_only_file, format!("{}\n", fs::read_to_string(&vp_only_file).unwrap())).unwrap();
    let (_, push_resp) = http_post_json(
        &base,
        "/api/commit",
        json!({"file_paths": [vp_only_file.to_string_lossy()], "commit_message": "Commit and push vp_only", "push": true}),
    )
    .await;
    assert_eq!(push_resp["push_ok"], true);
    assert_eq!(push_resp["results"][0]["pushed"], true);
}

#[tokio::test]
async fn test_accept_all_per_vp_block_and_batch_restore_via_http() {
    let tmp = tempfile::tempdir().unwrap();
    let tmp_path = tmp.path();
    let content_dir = tmp_path.join("vedAH_yajuH/content/ek");
    fs::create_dir_all(&content_dir).unwrap();
    let f_one = content_dir.join("01.md");
    fs::write(
        &f_one,
        "+++\ntitle = \"01\"\n+++\n\n## मन्त्रः १\n\n<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n**[[इमाम्|इमा᳓म्]]** **[[अमूम्|अमू᳓म्]]** **[[तत्|त᳓त्]]** +++(पा॰ 1.1.1!!)+++\n\n</details>\n\n## मन्त्रः २\n\n<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n**[[देवम्|देव᳓म्]]**\n\n</details>\n",
    )
    .unwrap();
    let f_two = content_dir.join("02.md");
    fs::write(
        &f_two,
        "+++\ntitle = \"02\"\n+++\n\n<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n**[[देवा|देवाः᳓]]**\n\n</details>\n",
    )
    .unwrap();

    let store = SessionStore::new(
        Some(&content_dir.to_string_lossy()),
        3,
        Some(&tmp_path.join("cache").to_string_lossy()),
    )
    .unwrap();
    let base = spawn_test_server(store).await;

    let pend = http_get_json(
        &base,
        &format!("/api/items?status_filter=pending&file_filter={}", f_one.to_string_lossy()),
    )
    .await;
    assert_eq!(pend["filtered_total"], 3);
    let b0: Vec<_> = pend["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|it| it["cluster_idx"] == 0)
        .collect();
    assert_eq!(b0.len(), 2);
    assert!(b0.iter().all(|it| it["vp_block_pending_count"] == 2));

    let (st, body) = http_post_json(
        &base,
        "/api/accept_all",
        json!({"item_id": b0[0]["item_id"], "sync_prefills": false}),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(body["touched"], 2);
    let one_after = fs::read_to_string(&f_one).unwrap();
    assert!(one_after.contains("इमा᳓म्") && !one_after.contains("[[इमाम्|इमा᳓म्]]"));
    assert!(one_after.contains("[[तत्|त᳓त्]]") && one_after.contains("[[देवम्|देव᳓म्]]"));

    let (ust, undo_res) = http_post_json(
        &base,
        "/api/restore_decisions",
        json!({"states": body["previous_states"], "sync_prefills": false}),
    )
    .await;
    assert_eq!(ust, 200);
    assert_eq!(undo_res["touched"], 2);
    let one_restored = fs::read_to_string(&f_one).unwrap();
    assert!(one_restored.contains("[[इमाम्|इमा᳓म्]]") && one_restored.contains("[[अमूम्|अमू᳓म्]]"));
}

#[tokio::test]
async fn test_submit_siblings_and_external_edit_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let tmp_path = tmp.path();
    let site = tmp_path.join("vishvAsa/vedAH_yajuH");
    let static_vp = site.join("static/ek/vishvAsa-prastutiH");
    let static_tk = site.join("static/ek/sarvASh_TIkAH");
    fs::create_dir_all(&static_vp).unwrap();
    fs::create_dir_all(&static_tk).unwrap();

    let vp_file = static_vp.join("10_yad.md");
    let tk_file = static_tk.join("10_yad.md");
    fs::write(
        &vp_file,
        "+++\ntitle = \"10\"\n+++\n\n[[सेन्द्रस्य|से᳓न्द्रस्य]] +++(note)+++ [[सगन्धर्वस्य|स᳓गन्धर्वस्य]]\n",
    )
    .unwrap();
    fs::write(
        &tk_file,
        "<details open><summary>पद-पाठः (यान्त्रिकः - 2/2 व्यत्यस्त-स्वराः)</summary>\n\n- सेन्द्रस्य → **से᳓न्द्रस्य** (बहुव्रीहिः पा॰ ६.२.१)\n- सगन्धर्वस्य → **स᳓गन्धर्वस्य** (बहुव्रीहिः पा॰ ६.२.१)\n\n</details>\n",
    )
    .unwrap();

    let store = SessionStore::new(
        Some(&site.join("static/ek").to_string_lossy()),
        2,
        Some(&tmp_path.join("cache").to_string_lossy()),
    )
    .unwrap();
    let base = spawn_test_server(store).await;
    let items = http_get_json(&base, "/api/items").await["items"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(items.len(), 2);

    let (fst, _) = http_post_json(
        &base,
        "/api/feedback",
        json!({"item_id": items[0]["item_id"], "feedback_text": "VP note", "target_mode": "vp"}),
    )
    .await;
    assert_eq!(fst, 200);
    let (rst, _) = http_post_json(
        &base,
        "/api/submit",
        json!({"item_id": items[1]["item_id"], "decision": "accept"}),
    )
    .await;
    assert_eq!(rst, 200);
    assert!(fs::read_to_string(&vp_file).unwrap().contains("स᳓गन्धर्वस्य"));

    let disk = fs::read_to_string(&vp_file)
        .unwrap()
        .replace("+++(note)+++", "+++(edited elsewhere)+++");
    fs::write(&vp_file, &disk).unwrap();
    let (r0st, _) = http_post_json(
        &base,
        "/api/submit",
        json!({"item_id": items[0]["item_id"], "decision": "accept"}),
    )
    .await;
    assert_eq!(r0st, 200);
    assert!(fs::read_to_string(&vp_file).unwrap().contains("से᳓न्द्रस्य"));

    let disk2 = fs::read_to_string(&vp_file)
        .unwrap()
        .replace("से᳓न्द्रस्य", "EXTERNALLY_CHANGED");
    fs::write(&vp_file, &disk2).unwrap();
    let (err_st, err_body) = http_post_json(
        &base,
        "/api/submit",
        json!({"item_id": items[0]["item_id"], "decision": "reject"}),
    )
    .await;
    assert_eq!(err_st, 400);
    assert!(err_body["detail"].as_str().unwrap().contains("Ctrl+R"));
}

#[test]
fn test_review_gui_embedded_js_syntax() {
    let html = load_rendered_html();
    assert!(html.contains("renderFullVP"));
    assert!(html.contains("formatPadapathaLineHtml"));
    assert!(html.contains("id=\"refreshBtn\""));
    assert!(html.contains("id=\"undoBtn\""));
    assert!(html.contains("id=\"helpPane\""));
    if let Some(node) = ["node", "/usr/bin/node", "/usr/local/bin/node"]
        .into_iter()
        .find(|p| Command::new(p).arg("--version").output().map(|o| o.status.success()).unwrap_or(false))
    {
        let start = html.rfind("<script>").unwrap() + "<script>".len();
        let end = start + html[start..].find("</script>").unwrap();
        let js = &html[start..end];
        let tmp = std::env::temp_dir().join("pada_svara_check.js");
        fs::write(&tmp, js).unwrap();
        let out = Command::new(node).arg("--check").arg(&tmp).output().unwrap();
        let _ = fs::remove_file(&tmp);
        assert!(
            out.status.success(),
            "node --check failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
