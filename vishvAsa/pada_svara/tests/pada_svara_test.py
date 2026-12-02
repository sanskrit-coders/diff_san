import os
import re
import subprocess
from pathlib import Path

from fastapi.testclient import TestClient

from doc_curation.md.content_processor.details import common as details_common
from doc_curation.sanskrit.accent import reconciler, validator
from pada_svara import review, review_gui


def _git(cwd: Path, *args: str) -> str:
  return subprocess.check_output(["git", "-C", str(cwd), *args], text=True)


def _init_git_repo(repo_dir: Path) -> None:
  repo_dir.mkdir(parents=True, exist_ok=True)
  _git(repo_dir, "init")
  _git(repo_dir, "config", "user.name", "Test Reviewer")
  _git(repo_dir, "config", "user.email", "reviewer@example.org")


def test_feedback_comment_formatting_and_extraction():
  assert review.format_feedback_comment("") == ""
  assert review.format_feedback_comment("   ") == ""
  assert review.format_feedback_comment("Are you sure?") == "+++(Are you sure?!!)+++"
  assert review.format_feedback_comment("Are you sure?!!") == "+++(Are you sure?!!)+++"
  assert review.format_feedback_comment("+++(Are you sure?!!)+++") == "+++(Are you sure?!!)+++"
  assert review.format_feedback_comment("Check (MW)") == "+++(Check (MW)!!)+++"
  assert review.extract_feedback_inner(" +++(Are you sure?!!)+++") == "Are you sure?!!"
  assert review.extract_feedback_inner(" +++(Check (MW)!!)+++") == "Check (MW)!!"


def test_scan_inline_context_window_and_feedback_insertion(tmp_path: Path):
  cache_dir = str(tmp_path / "cache")
  content_dir = tmp_path / "vedAH_yajuH" / "content" / "maitrAyaNIyam" / "saMhitA" / "sarva-prastutiH"
  content_dir.mkdir(parents=True)
  md_file = content_dir / "01.md"

  aranya_pp = "- अ᳓रण्या → **अर᳓ण्या** (*TS*-0/2, *RV*-0/6, *TB*-0/1, *AV*-0/1, *SB-M*-0/14, *SB-K*-0/11, *MS*-0/2, प्रातिपदिकम् अर᳓णि/अर᳓णी (*MW*))"
  md_file.write_text(
    "+++\ntitle = \"01\"\n+++\n\n"
    "## मन्त्रः १\n\n"
    "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n"
    "इमा᳓म् **[[अ᳓रण्या|अर᳓ण्या]]** ते᳓जसा\n\n"
    "</details>\n\n"
    "<details><summary>पद-पाठः (यान्त्रिकः - 1/5 व्यत्यस्त-स्वराः)</summary>\n\n"
    "- इमा᳓म् (*TS*-14, *RV*-20)\n"
    "- ते᳓जसा (*TS*-5, *RV*-3)\n"
    f"{aranya_pp}\n"
    "- देवाः᳓ (*TS*-40, *RV*-60)\n"
    "- नमः᳓ (*TS*-99, *RV*-80)\n\n"
    "</details>\n",
    encoding="utf-8",
  )

  scan = review.scan_directory(str(content_dir))
  assert len(scan["items"]) == 1
  item = scan["items"][0]
  assert item.kind == "both"
  assert item.vp_sug_old == "अ᳓रण्या"
  assert item.vp_sug_new == "अर᳓ण्या"
  assert len(item.vp_highlight_ranges) == 1
  s, e = item.vp_highlight_ranges[0]
  assert "[[अ᳓रण्या|अर᳓ण्या]]" in item.vp_raw_body[s:e]

  d0 = item.to_dict(n_context=0)
  assert d0["pp_context_before"] == []
  assert d0["pp_target_line"] == aranya_pp
  assert d0["pp_context_after"] == []

  d1 = item.to_dict(n_context=1)
  assert d1["pp_context_before"] == ["- ते᳓जसा (*TS*-5, *RV*-3)"]
  assert d1["pp_target_line"] == aranya_pp
  assert d1["pp_context_after"] == ["- देवाः᳓ (*TS*-40, *RV*-60)"]

  d3 = item.to_dict(n_context=3)
  assert len(d3["pp_context_before"]) == 2
  assert len(d3["pp_context_after"]) == 2

  res = review.insert_feedback_for_item(item, "Are you sure?", scan_dir=str(content_dir))
  expected_line = f"{aranya_pp} +++(Are you sure?!!)+++"
  assert res["pp_target_line"] == expected_line
  assert item.existing_feedback == "Are you sure?!!"
  assert expected_line in md_file.read_text(encoding="utf-8")

  # Confirm the updated पद-पाठः block still parses cleanly and passes validator checks
  pp_blocks = [
    blk for blk in details_common.parse_details(
      md_file.read_text(encoding="utf-8"), skip_js_includes=False, leaves_only=True, require_summary=True
    )
    if blk.title.startswith("पद-पाठः")
  ]
  assert len(pp_blocks) == 1
  parsed = reconciler.parse_padapatha_items(pp_blocks[0].body)
  assert len(parsed) == 5
  assert parsed[2].vyat is True and parsed[2].ar == "अ᳓रण्या" and parsed[2].ref == "अर᳓ण्या"
  assert validator.validate_padapatha_block(pp_blocks[0].title, pp_blocks[0].body) == []

  # Updating and clearing feedback works cleanly without duplicating markers
  review.insert_feedback_for_item(item, "Check RV accent too!!", scan_dir=str(content_dir))
  txt2 = md_file.read_text(encoding="utf-8")
  assert f"{aranya_pp} +++(Check RV accent too!!)+++" in txt2
  assert "Are you sure" not in txt2

  review.insert_feedback_for_item(item, "", scan_dir=str(content_dir))
  txt3 = md_file.read_text(encoding="utf-8")
  assert "+++" not in txt3.split("</summary>", 2)[2]
  assert f"{aranya_pp}\n" in txt3

  # State roundtrip outside git
  state = review.load_review_state(str(content_dir), cache_dir=cache_dir)
  state["decisions"][item.item_id] = "accept"
  review.save_review_state(str(content_dir), state, cache_dir=cache_dir)
  reloaded = review.load_review_state(str(content_dir), cache_dir=cache_dir)
  assert reloaded["decisions"][item.item_id] == "accept"


def test_split_static_nested_js_include_dedup_and_prefill_sync(tmp_path: Path):
  site = tmp_path / "vedAH_yajuH"
  static_vp = site / "static" / "ek" / "vishvAsa-prastutiH"
  static_tk = site / "static" / "ek" / "sarvASh_TIkAH"
  content_dir = site / "content" / "ek"
  cross_tk_dir = tmp_path / "vedAH" / "static" / "av" / "sarvASh_TIkAH"
  static_vp.mkdir(parents=True)
  static_tk.mkdir(parents=True)
  content_dir.mkdir(parents=True)
  cross_tk_dir.mkdir(parents=True)

  vp_file = static_vp / "01.md"
  tk_file = static_tk / "01.md"
  vp_file.write_text("अ᳓ग्नये **[[स्वाहा᳓|स्वा᳓हा]]**\n", encoding="utf-8")
  tk_file.write_text(
    "<details open><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n"
    "- अ᳓ग्नये (*TS*-5)\n"
    "- स्वाहा᳓ → **स्वा᳓हा** (*TS*-0/10, *RV*-0/8)\n\n"
    "</details>\n",
    encoding="utf-8",
  )

  # Historical pp_only pair (VP has NO [[OLD|NEW]]) must NOT be emitted
  (static_vp / "00_hist.md").write_text("स᳓रस्-वते᳓ ऽनु मन्यस्व।\n", encoding="utf-8")
  (static_tk / "00_hist.md").write_text(
    "<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n"
    "- स᳓रस्-व᳓ते → **स᳓रस्-वते** (*TS*-5)\n\n"
    "</details>\n",
    encoding="utf-8",
  )

  # Composite static VP file with <div class="js_include"> wrapping 01.md AND stale prefill to already-resolved 02_clean.md
  (static_vp / "02_clean.md").write_text("या᳓ **दे᳓वी**\n", encoding="utf-8")
  (static_tk / "02_clean.md").write_text(
    "<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n- याः᳓ (*RV*-5)\n- दे᳓वी (*RV*-5)\n\n</details>\n",
    encoding="utf-8",
  )
  comp_vp = static_vp / "99_comp.md"
  comp_vp.write_text(
    '<div class="js_include" url="/vedAH_yajuH/ek/vishvAsa-prastutiH/01.md" open>\n'
    "अ᳓ग्नये **[[स्वाहा᳓|स्वा᳓हा]]**\n"
    "</div>\n"
    '<div class="js_include" url="/vedAH_yajuH/ek/vishvAsa-prastutiH/02_clean.md" open>\n'
    "या᳓ [[दे᳓वी|देवी᳓]]\n"
    "</div>\n",
    encoding="utf-8",
  )

  # Cross-repo pairing (no sibling in static_tk) via host content file whose commentary contains ##### headings
  cross_vp = static_vp / "03_cross.md"
  cross_tk = cross_tk_dir / "26_cross.md"
  cross_vp.write_text("कृत्या᳓ [[व्यज्यते|व्य᳙ज्यते]] ।\n", encoding="utf-8")
  cross_tk.write_text(
    "<details><summary>Whitney</summary>\n\n##### Notes\nCross note\n</details>\n\n"
    "<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n"
    "- कृत्या᳓ (*RV*-2)\n"
    "- वि → **वि᳓** (*RV*-952)\n"
    "- अज्यते (*MS*-1)\n\n"
    "</details>\n",
    encoding="utf-8",
  )

  # Two host content files referencing includes (one prefilled, one unfilled) + cross-repo pairing
  host_prefilled = content_dir / "host_prefilled.md"
  host_unfilled = content_dir / "host_unfilled.md"
  host_prefilled.write_text(
    '<div class="js_include" url="/vedAH_yajuH/ek/prose.md">\n'
    '<div class="js_include" url="/vedAH_yajuH/ek/vishvAsa-prastutiH/01.md" open>\n'
    "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n"
    "अ᳓ग्नये **[[स्वाहा᳓|स्वा᳓हा]]**\n\n"
    "</details>\n"
    "</div>\n"
    '<div class="js_include" url="/vedAH_yajuH/ek/sarvASh_TIkAH/01.md">\n'
    "<details open><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n"
    "- अ᳓ग्नये (*TS*-5)\n"
    "- स्वाहा᳓ → **स्वा᳓हा** (*TS*-0/10, *RV*-0/8)\n\n"
    "</details>\n"
    "</div>\n"
    "</div>\n"
    '<div class="js_include" url="/vedAH_yajuH/ek/vishvAsa-prastutiH/03_cross.md" open></div>\n'
    '<div class="js_include" url="/vedAH/av/sarvASh_TIkAH/26_cross.md">\n'
    "<details><summary>Whitney</summary>\n\n##### Notes\nCross note\n</details>\n\n"
    "<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n"
    "- कृत्या᳓ (*RV*-2)\n"
    "- वि → **वि᳓** (*RV*-952)\n"
    "- अज्यते (*MS*-1)\n\n"
    "</details>\n"
    "</div>\n",
    encoding="utf-8",
  )
  host_unfilled.write_text(
    '<div class="js_include" url="/vedAH_yajuH/ek/vishvAsa-prastutiH/01.md" open></div>\n'
    '<div class="js_include" url="/vedAH_yajuH/ek/sarvASh_TIkAH/01.md"></div>\n',
    encoding="utf-8",
  )

  # Scanning static root skips historical pp_only, ignores stale prefill in 99_comp.md, dedups 01.md, and pairs 03_cross.md!
  static_scan = review.scan_directory(str(site / "static" / "ek"))
  assert len(static_scan["items"]) == 2
  by_vp_name = {os.path.basename(x.vp_file or ""): x for x in static_scan["items"]}
  assert set(by_vp_name) == {"01.md", "03_cross.md"}
  it01 = by_vp_name["01.md"]
  it03 = by_vp_name["03_cross.md"]
  assert os.path.normpath(str(vp_file)) in it01.relevant_files
  assert os.path.normpath(str(tk_file)) in it01.relevant_files
  assert os.path.normpath(str(comp_vp)) in it01.host_files
  assert it03.kind == "both"
  assert it03.pp_file == os.path.normpath(str(cross_tk))
  assert "वि᳓" in it03.pp_line_core

  # Verify vishvAsa-relative paths everywhere including to_dict and file summaries
  d01 = it01.to_dict(hugo_base_dir=str(tmp_path))
  assert d01["rel_path"] == "vedAH_yajuH/static/ek/vishvAsa-prastutiH/01.md"
  assert d01["pp_rel"] == "vedAH_yajuH/static/ek/sarvASh_TIkAH/01.md"
  assert "vedAH_yajuH/static/ek/vishvAsa-prastutiH/99_comp.md" in d01["host_files_rel"]
  assert all(rf["short"].startswith(("vedAH_yajuH/", "vedAH/")) for rf in d01["relevant_files"])
  sums = review.compute_file_summaries(static_scan, {"decisions": {}, "file_overrides": {}})
  assert all(s["rel_display"].startswith(("vedAH_yajuH/", "vedAH/")) for s in sums)

  # Scanning content deduplicates host_prefilled and host_unfilled to canonical static files and pairs 03_cross
  content_scan = review.scan_directory(str(content_dir))
  assert len(content_scan["items"]) == 2
  by_vp_c = {os.path.basename(x.vp_file or ""): x for x in content_scan["items"]}
  it = by_vp_c["01.md"]
  assert it.pp_file == os.path.normpath(str(tk_file))
  assert it.vp_file == os.path.normpath(str(vp_file))
  assert os.path.normpath(str(host_prefilled)) in it.host_files
  assert os.path.normpath(str(host_unfilled)) in it.host_files
  assert by_vp_c["03_cross.md"].kind == "both"
  assert by_vp_c["03_cross.md"].pp_file == os.path.normpath(str(cross_tk))

  # Feedback inserted into canonical static pp_file syncs prefilled host without touching unfilled host
  res = review.insert_feedback_for_item(
    it,
    "Confirm svara here",
    sync_prefills=True,
    hugo_base_dir=str(tmp_path),
    scan_dir=str(content_dir),
  )
  assert os.path.normpath(str(tk_file)) in res["edited_files"]
  assert os.path.normpath(str(host_prefilled)) in res["refreshed_hosts"]
  assert "+++(Confirm svara here!!)+++" in tk_file.read_text(encoding="utf-8")
  assert "+++(Confirm svara here!!)+++" in host_prefilled.read_text(encoding="utf-8")
  assert "url=" in host_unfilled.read_text(encoding="utf-8") and "+++" not in host_unfilled.read_text(encoding="utf-8")


def test_sandhi_compound_fallback_alignment():
  pp_items = [
    reconciler.PadapathaItem(ar="अ᳓पः", ref="अपः᳓", prov="", vyat=True, solid=True),
    reconciler.PadapathaItem(ar="अशान", ref="अशान", prov="", vyat=False, solid=True),
    reconciler.PadapathaItem(ar="आचार्य-अधी᳓नः", ref="आचार्य-अधी᳓नः", prov="", vyat=False, solid=True),
    reconciler.PadapathaItem(ar="वि", ref="वि᳓", prov="", vyat=True, solid=True),
    reconciler.PadapathaItem(ar="अज्यते", ref="अज्यते", prov="", vyat=False, solid=True),
  ]
  assert review._fallback_match_pp_index("अ᳓पोऽशान", "अपो᳙ऽशान", pp_items) == 0
  assert review._fallback_match_pp_index("आचार्याधीनो᳓", "आचार्याधी᳓नो", pp_items) == 2
  assert review._fallback_match_pp_index("व्यज्यते", "व्य᳙ज्यते", pp_items) == 3


def test_vp_only_feedback_fallback_and_scoped_git_commit_via_fastapi(tmp_path: Path):
  repo = tmp_path / "vedAH_yajuH"
  _init_git_repo(repo)
  content_dir = repo / "content" / "kAThakam" / "saMhitA" / "sarva-prastutiH"
  content_dir.mkdir(parents=True)

  accepted_file = content_dir / "01_accepted.md"
  vp_only_file = content_dir / "02_vp_only.md"
  unrelated_dirty = repo / "content" / "unrelated_dirty.md"
  unrelated_staged = repo / "content" / "unrelated_staged.md"
  untracked_new = content_dir / "03_untracked_new.md"

  accepted_file.write_text("# initial\n", encoding="utf-8")
  vp_only_file.write_text("# initial\n", encoding="utf-8")
  unrelated_dirty.write_text("clean\n", encoding="utf-8")
  unrelated_staged.write_text("clean\n", encoding="utf-8")
  _git(repo, "add", ".")
  _git(repo, "commit", "-m", "initial corpus")

  # Introduce dirty modifications and an unrelated pre-staged change simulating another active session
  unrelated_staged.write_text("concurrent staged edit\n", encoding="utf-8")
  _git(repo, "add", str(unrelated_staged.relative_to(repo)))
  unrelated_dirty.write_text("concurrent unstaged edit\n", encoding="utf-8")

  accepted_file.write_text(
    "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n"
    "अ᳓ग्निम् **[[ई᳓ळे|ईळे᳓]]**\n\n"
    "</details>\n\n"
    "<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n"
    "- ई᳓ळे → **ईळे᳓** (*RV*-0/5)\n\n"
    "</details>\n",
    encoding="utf-8",
  )
  vp_only_file.write_text(
    "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n"
    "स᳓मिधा **[[अ᳓ग्निम्|अग्नि᳓म्]]**\n\n"
    "</details>\n",
    encoding="utf-8",
  )
  untracked_new.write_text(
    "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n"
    "इ᳓डया **[[पदे᳓|प᳓दे]]**\n\n"
    "</details>\n\n"
    "<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n"
    "- पदे᳓ → **प᳓दे** (*RV*-0/3)\n\n"
    "</details>\n",
    encoding="utf-8",
  )

  app = review_gui.create_app(str(content_dir), default_n=2, cache_dir=str(tmp_path / "cache"))
  client = TestClient(app)

  assert client.get("/").status_code == 200
  presets = client.get("/api/presets").json()
  assert presets["default_n"] == 2
  ved_root = tmp_path / "vishvAsa_root"
  for rel in ("vedAH_Rk/static", "vedAH_Rk/content", "vedAH_yajuH/static", "other_repo/static"):
    (ved_root / rel).mkdir(parents=True)
  discovered = review_gui._discover_vedah_dirs(ved_root)
  assert discovered == [
    str(ved_root / "vedAH_Rk" / "static"),
    str(ved_root / "vedAH_Rk" / "content"),
    str(ved_root / "vedAH_yajuH" / "static"),
  ]
  sub_a = ved_root / "vedAH_yajuH" / "static" / "taittirIyam"
  sub_a.mkdir()
  assert str(sub_a) in review_gui._suggest_dirs(str(ved_root / "vedAH_yajuH" / "static"), ved_root)
  assert str(ved_root / "vedAH_Rk" / "static") in review_gui._suggest_dirs("rk stat", ved_root)
  sug_resp = client.get("/api/dir_suggest", params={"q": str(content_dir.parent)})
  assert sug_resp.status_code == 200 and str(content_dir) in sug_resp.json()["suggestions"]

  items_resp = client.get("/api/items", params={"n_context": 2, "page_size": 50}).json()
  assert items_resp["filtered_total"] == 3
  items_by_rel = {os.path.basename(it["display_file"]): it for it in items_resp["items"]}
  assert set(items_by_rel) == {"01_accepted.md", "02_vp_only.md", "03_untracked_new.md"}
  assert items_by_rel["02_vp_only.md"]["kind"] == "vp_only"

  # Submit Accept on modified file and untracked new file -> edits only विश्वास-प्रस्तुतिः, leaves पद-पाठः intact
  sub1 = client.post(
    "/api/submit",
    json={"item_id": items_by_rel["01_accepted.md"]["item_id"], "decision": "accept"},
  ).json()
  sub2 = client.post(
    "/api/submit",
    json={"item_id": items_by_rel["03_untracked_new.md"]["item_id"], "decision": "accept"},
  ).json()
  assert sub1["decision"] == "accept"
  assert "अ᳓ग्निम् **ईळे᳓**" in accepted_file.read_text(encoding="utf-8")
  assert "- ई᳓ळे → **ईळे᳓** (*RV*-0/5)" in accepted_file.read_text(encoding="utf-8")
  assert "इ᳓डया **प᳓दे**" in untracked_new.read_text(encoding="utf-8")
  assert "- पदे᳓ → **प᳓दे** (*RV*-0/3)" in untracked_new.read_text(encoding="utf-8")

  marked = set(sub2["summary"]["marked_files"])
  assert str(accepted_file) in marked
  assert str(untracked_new) in marked
  assert str(vp_only_file) not in marked

  # Submit Reject + Feedback together on vp_only item -> keeps OLD in VP and appends +++(FEEDBACK!!)+++
  sub_vp = client.post(
    "/api/submit",
    json={
      "item_id": items_by_rel["02_vp_only.md"]["item_id"],
      "decision": "reject",
      "feedback_text": "Verify udātta shift",
    },
  ).json()
  assert sub_vp["decision"] == "reject"
  assert sub_vp["existing_feedback"] == "Verify udātta shift!!"
  vp_txt = vp_only_file.read_text(encoding="utf-8")
  assert "**अ᳓ग्निम्**" in vp_txt and "[[अ᳓ग्निम्|अग्नि᳓म्]]" not in vp_txt
  assert "+++(Verify udātta shift!!)+++" in vp_txt

  # Status filter counts match
  assert client.get("/api/items", params={"status_filter": "accept"}).json()["filtered_total"] == 2
  assert client.get("/api/items", params={"status_filter": "reject"}).json()["filtered_total"] == 1
  assert client.get("/api/items", params={"status_filter": "has_feedback"}).json()["filtered_total"] == 1
  assert client.get("/api/items", params={"status_filter": "pending"}).json()["filtered_total"] == 0

  # Diff endpoint works for modified file
  diff_resp = client.get("/api/diff", params={"file_path": str(accepted_file)}).json()
  assert "ईळे᳓" in diff_resp["diff"]

  # Commit ONLY the marked files via /api/commit and verify concurrent staged + dirty files survive intact!
  commit_resp = client.post(
    "/api/commit",
    json={"file_paths": sorted(marked), "commit_message": "Accept verified accent suggestions"},
  ).json()
  assert len(commit_resp["results"]) == 1
  res0 = commit_resp["results"][0]
  assert res0["sha"]
  assert res0["preserved_pre_staged"] == 1
  committed_names = _git(repo, "show", "--name-only", "--format=", "HEAD").splitlines()
  assert set(committed_names) == {
    str(accepted_file.relative_to(repo)),
    str(untracked_new.relative_to(repo)),
  }

  # Concurrent pre-staged file is STILL staged; concurrent dirty file is STILL unstaged-dirty; vp_only holds rejected+feedback
  assert _git(repo, "diff", "--cached", "--name-only").strip() == "content/unrelated_staged.md"
  status_lines = _git(repo, "status", "--porcelain").splitlines()
  assert "M  content/unrelated_staged.md" in status_lines
  assert " M content/unrelated_dirty.md" in status_lines
  assert any("02_vp_only.md" in ln for ln in status_lines)
  assert not any("01_accepted.md" in ln or "03_untracked_new.md" in ln for ln in status_lines)
  assert commit_resp["summary"]["marked_files"] == []

  # Batch select-all / clear via /api/file_mark and Commit + Push via /api/commit(push=True)
  bare_remote = tmp_path / "remote.git"
  _git(tmp_path, "init", "--bare", str(bare_remote))
  branch_name = _git(repo, "branch", "--show-current").strip()
  _git(repo, "remote", "add", "origin", str(bare_remote))
  _git(repo, "push", "-u", "origin", branch_name)

  mark_all = client.post(
    "/api/file_mark",
    json={"file_paths": [str(vp_only_file), str(unrelated_dirty)], "marked": True},
  ).json()
  assert set(mark_all["summary"]["marked_files"]) == {str(vp_only_file.resolve())}
  clr_all = client.post(
    "/api/file_mark",
    json={"file_paths": [str(vp_only_file)], "marked": False},
  ).json()
  assert clr_all["summary"]["marked_files"] == []

  vp_only_file.write_text(vp_only_file.read_text(encoding="utf-8") + "\n", encoding="utf-8")
  push_resp = client.post(
    "/api/commit",
    json={"file_paths": [str(vp_only_file)], "commit_message": "Commit and push vp_only", "push": True},
  ).json()
  assert push_resp["push_ok"] is True
  assert push_resp["results"][0]["pushed"] is True
  remote_heads = _git(bare_remote, "show", "--name-only", "--format=", f"refs/heads/{branch_name}").splitlines()
  assert str(vp_only_file.relative_to(repo)) in remote_heads
  assert _git(repo, "diff", "--cached", "--name-only").strip() == "content/unrelated_staged.md"


def test_accept_all_per_vp_block_and_batch_restore_via_fastapi(tmp_path: Path):
  from fastapi.testclient import TestClient
  from pada_svara import review_gui

  repo = tmp_path / "vedAH_yajuH"
  content_dir = repo / "content" / "ek"
  content_dir.mkdir(parents=True)
  f_one = content_dir / "01.md"
  f_one.write_text(
    "+++\ntitle = \"01\"\n+++\n\n"
    "## मन्त्रः १\n\n"
    "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n"
    "**[[इमाम्|इमा᳓म्]]** **[[अमूम्|अमू᳓म्]]** **[[तत्|त᳓त्]]** +++(पा॰ 1.1.1!!)+++\n\n"
    "</details>\n\n"
    "## मन्त्रः २\n\n"
    "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n"
    "**[[देवम्|देव᳓म्]]**\n\n"
    "</details>\n",
    encoding="utf-8",
  )
  f_two = content_dir / "02.md"
  f_two.write_text(
    "+++\ntitle = \"02\"\n+++\n\n"
    "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n"
    "**[[देवा|देवाः᳓]]**\n\n"
    "</details>\n",
    encoding="utf-8",
  )

  app = review_gui.create_app(initial_dir=str(content_dir), cache_dir=str(tmp_path / "cache"))
  client = TestClient(app)
  pend = client.get("/api/items", params={"status_filter": "pending", "file_filter": str(f_one)}).json()
  assert pend["filtered_total"] == 3
  b0_items = [it for it in pend["items"] if it["cluster_idx"] == 0]
  b1_items = [it for it in pend["items"] if it["cluster_idx"] == 1]
  assert len(b0_items) == 2 and all(it["vp_block_pending_count"] == 2 for it in b0_items)
  assert len(b1_items) == 1 and b1_items[0]["vp_block_pending_count"] == 1

  # Accept all in Block 0 only (does not touch Block 0's With !! item, Block 1 in same file, or f_two)
  res = client.post(
    "/api/accept_all",
    json={"item_id": b0_items[0]["item_id"], "sync_prefills": False},
  )
  assert res.status_code == 200
  body = res.json()
  assert body["touched"] == 2
  assert len(body["previous_states"]) == 2 and all(st["decision"] == "pending" for st in body["previous_states"])
  one_after = f_one.read_text(encoding="utf-8")
  assert "इमा᳓म्" in one_after and "[[इमाम्|इमा᳓म्]]" not in one_after
  assert "अमू᳓म्" in one_after and "[[अमूम्|अमू᳓म्]]" not in one_after
  assert "[[तत्|त᳓त्]]" in one_after
  assert "[[देवम्|देव᳓म्]]" in one_after
  assert "[[देवा|देवाः᳓]]" in f_two.read_text(encoding="utf-8")

  pend_after = client.get("/api/items", params={"status_filter": "pending", "file_filter": str(f_one)}).json()
  assert pend_after["filtered_total"] == 1 and pend_after["items"][0]["vp_sug_old"] == "देवम्"

  # Restore batch undo via /api/restore_decisions
  undo_res = client.post(
    "/api/restore_decisions",
    json={"states": body["previous_states"], "sync_prefills": False},
  )
  assert undo_res.status_code == 200
  assert undo_res.json()["touched"] == 2
  one_restored = f_one.read_text(encoding="utf-8")
  assert "[[इमाम्|इमा᳓म्]]" in one_restored and "[[अमूम्|अमू᳓म्]]" in one_restored


def test_submit_accept_reject_only_alters_prastuti_and_handles_siblings(tmp_path: Path):
  site = tmp_path / "vedAH_yajuH"
  static_vp = site / "static" / "ek" / "vishvAsa-prastutiH"
  static_tk = site / "static" / "ek" / "sarvASh_TIkAH"
  static_vp.mkdir(parents=True)
  static_tk.mkdir(parents=True)

  vp_file = static_vp / "05_dup.md"
  tk_file = static_tk / "05_dup.md"
  orig_tk = (
    "<details open><summary>पद-पाठः (यान्त्रिकः - 2/2 व्यत्यस्त-स्वराः)</summary>\n\n"
    "- ते → **ते᳓** (*RV*-10)\n"
    "- ते → **ते᳓** (*RV*-10)\n\n"
    "</details>\n"
  )
  vp_file.write_text('+++\ntitle = "05"\n+++\n\n[[ते|ते᳓]] च [[ते|ते᳓]]\n', encoding="utf-8")
  tk_file.write_text(orig_tk, encoding="utf-8")

  app = review_gui.create_app(str(site / "static" / "ek"), default_n=2, cache_dir=str(tmp_path / "cache"))
  client = TestClient(app)
  items = client.get("/api/items").json()["items"]
  assert len(items) == 2

  # Accept item 0, Reject item 1
  r0 = client.post("/api/submit", json={"item_id": items[0]["item_id"], "decision": "accept"}).json()
  assert r0["vp_raw_body"] == "ते᳓ च [[ते|ते᳓]]"
  assert tk_file.read_text(encoding="utf-8") == orig_tk

  r1 = client.post("/api/submit", json={"item_id": items[1]["item_id"], "decision": "reject"}).json()
  assert r1["vp_raw_body"] == "ते᳓ च ते"
  assert tk_file.read_text(encoding="utf-8") == orig_tk

  # Flip item 0 Accept -> Reject, leaving item 1 untouched
  r0_flip = client.post("/api/submit", json={"item_id": items[0]["item_id"], "decision": "reject"}).json()
  assert r0_flip["vp_raw_body"] == "ते च ते"
  assert tk_file.read_text(encoding="utf-8") == orig_tk

  # Submit feedback ONLY on item 0 -> padapatha gets +++(Check enclitic!!)+++ while VP remains 'ते च ते'
  r0_fb = client.post(
    "/api/submit",
    json={"item_id": items[0]["item_id"], "decision": "reject", "feedback_text": "Check enclitic"},
  ).json()
  assert "+++(Check enclitic!!)+++" in tk_file.read_text(encoding="utf-8")
  assert "ते च ते" in vp_file.read_text(encoding="utf-8")
  assert r0_fb["existing_feedback"] == "Check enclitic!!"


def test_vp_decision_fallback_after_external_edit_and_vp_feedback_sibling_sync(tmp_path: Path):
  from fastapi.testclient import TestClient
  from pada_svara import review_gui

  site = tmp_path / "vishvAsa" / "vedAH_yajuH"
  static_vp = site / "static" / "ek" / "vishvAsa-prastutiH"
  static_tk = site / "static" / "ek" / "sarvASh_TIkAH"
  static_vp.mkdir(parents=True)
  static_tk.mkdir(parents=True)

  vp_file = static_vp / "10_yad.md"
  tk_file = static_tk / "10_yad.md"
  vp_file.write_text(
    '+++\ntitle = "10"\n+++\n\n[[सेन्द्रस्य|से᳓न्द्रस्य]] +++(note)+++ [[सगन्धर्वस्य|स᳓गन्धर्वस्य]]\n',
    encoding="utf-8",
  )
  tk_file.write_text(
    "<details open><summary>पद-पाठः (यान्त्रिकः - 2/2 व्यत्यस्त-स्वराः)</summary>\n\n"
    "- सेन्द्रस्य → **से᳓न्द्रस्य** (बहुव्रीहिः पा॰ ६.२.१)\n"
    "- सगन्धर्वस्य → **स᳓गन्धर्वस्य** (बहुव्रीहिः पा॰ ६.२.१)\n\n"
    "</details>\n",
    encoding="utf-8",
  )

  app = review_gui.create_app(str(site / "static" / "ek"), default_n=2, cache_dir=str(tmp_path / "cache"))
  client = TestClient(app)
  items = client.get("/api/items").json()["items"]
  assert len(items) == 2

  # 1. Writing VP feedback on item 0 must keep sibling item 1's vp_raw_body & highlight synced
  fb_resp = client.post(
    "/api/feedback",
    json={"item_id": items[0]["item_id"], "feedback_text": "VP note", "target_mode": "vp"},
  )
  assert fb_resp.status_code == 200
  pending_after_fb = client.get("/api/items", params={"status_filter": "pending"}).json()
  assert pending_after_fb["summary"]["counts"]["pending"] == 1
  assert pending_after_fb["summary"]["counts"]["with_feedback"] == 1
  assert [x["item_id"] for x in pending_after_fb["items"]] == [items[1]["item_id"]]
  fb_only = client.get("/api/items", params={"status_filter": "has_feedback"}).json()
  assert [x["item_id"] for x in fb_only["items"]] == [items[0]["item_id"]]
  assert any(f["counts"]["pending"] == 1 and f["counts"]["with_feedback"] == 1 for f in fb_only["summary"]["files"])
  r1_ok = client.post("/api/submit", json={"item_id": items[1]["item_id"], "decision": "accept"})
  assert r1_ok.status_code == 200
  assert "स᳓गन्धर्वस्य" in vp_file.read_text(encoding="utf-8")
  assert "[[सगन्धर्वस्य|स᳓गन्धर्वस्य]]" not in vp_file.read_text(encoding="utf-8")

  # 2. Unrelated external edit on disk (without rescanning) still allows token-level fallback on remaining item 0
  disk = vp_file.read_text(encoding="utf-8").replace("+++(note)+++", "+++(edited elsewhere)+++")
  vp_file.write_text(disk, encoding="utf-8")
  r0_ok = client.post("/api/submit", json={"item_id": items[0]["item_id"], "decision": "accept"})
  assert r0_ok.status_code == 200
  assert "से᳓न्द्रस्य" in vp_file.read_text(encoding="utf-8")

  # 3. If the target token itself is resolved externally before rescanning, return an actionable Ctrl+R error
  vp_file.write_text(
    vp_file.read_text(encoding="utf-8").replace("से᳓न्द्रस्य", "EXTERNALLY_CHANGED"),
    encoding="utf-8",
  )
  r0_err = client.post("/api/submit", json={"item_id": items[0]["item_id"], "decision": "reject"})
  assert r0_err.status_code == 400
  assert "Ctrl+R" in r0_err.json()["detail"]


def test_review_gui_embedded_js_syntax(tmp_path: Path):
  import json
  import shutil

  m = re.search(r"<script>(.*?)</script>", review_gui._RENDERED_HTML, re.S)
  assert m is not None
  js = m.group(1)
  assert '--dev: "Tiro Devanagari Sanskrit", "Adishila SanVedic", "Noto Sans Devanagari", "Annapurna SIL", serif;' in review_gui._RENDERED_HTML
  assert "--dev-font-size: 26px;" in review_gui._RENDERED_HTML
  assert "applyEditorFont" in review_gui._RENDERED_HTML
  assert 'id="refreshBtn"' in review_gui._RENDERED_HTML and 'onclick="reloadUi()"' in review_gui._RENDERED_HTML
  assert 'id="undoBtn"' in review_gui._RENDERED_HTML and 'onclick="undoLastAction()"' in review_gui._RENDERED_HTML
  assert 'id="helpBtn"' in review_gui._RENDERED_HTML and 'id="helpPane"' in review_gui._RENDERED_HTML
  assert "header button {" in review_gui._RENDERED_HTML and ">Scan</button>" in review_gui._RENDERED_HTML
  assert "header #scanSpinner {" in review_gui._RENDERED_HTML
  assert review_gui._load_rendered_html() == review_gui._RENDERED_HTML
  hdr_top = review_gui._RENDERED_HTML.split("<header>", 1)[1].split("</div>", 1)[0]
  assert "Vedic Accent Fix Reviewer" not in hdr_top
  assert "Vedic Accent Fix Reviewer" in review_gui._RENDERED_HTML.split('id="helpPane"', 1)[1]
  assert "Included in:" not in review_gui._RENDERED_HTML
  assert 'document.getElementById("dirInput")' in js
  assert "renderFullVP" in js
  assert "formatPadapathaLineHtml" in js
  assert 'ev.key === "1"' in js and 'ev.key === "2"' in js and 'ev.key === "3"' in js
  assert 'ev.key === "Enter"' in js
  if shutil.which("node"):
    js_path = tmp_path / "review_gui.js"
    js_path.write_text(js, encoding="utf-8")
    subprocess.check_call(["node", "--check", str(js_path)])

    vp_body_sample = "+++(टीका)+++ गृ᳓ह्याभ्यस् [[अवसा᳓नेभ्य᳓स्|अवसा᳓नेभ्यस्]] **[[स्वाहा᳓|स्वा᳓हा]]**"
    tok = "[[स्वाहा᳓|स्वा᳓हा]]"
    tok_s = vp_body_sample.index(tok)
    sample_data = {
      "filtered_total": 1,
      "page": 1,
      "page_size": 25,
      "total_pages": 1,
      "summary": {
        "total_items": 1,
        "counts": {"pending": 1, "accept": 0, "reject": 0, "with_feedback": 0},
        "files": [],
        "marked_files": [],
      },
      "items": [
        {
          "item_id": "abc123",
          "rel_path": "vedAH_yajuH/static/ek/vishvAsa-prastutiH/01.md",
          "section_heading": "",
          "kind": "both",
          "vp_file": "/tmp/vp.md",
          "vp_summary": "विश्वास-प्रस्तुतिः",
          "vp_raw_body": vp_body_sample,
          "vp_highlight_ranges": [[tok_s, tok_s + len(tok)]],
          "pp_summary": "पद-पाठः (यान्त्रिकः)",
          "pp_file": "/tmp/tk.md",
          "pp_target_idx": 1,
          "pp_total_lines": 3,
          "pp_context_before": ["- गृ᳓ह्याभ्यः (*TS*-1)"],
          "pp_target_line": "- स्वाहा᳓ → **स्वा᳓हा** (*TS*-0/10) +++(Are you sure?!!)+++",
          "pp_context_after": ["- नमः᳓ (*RV*-5)"],
          "pp_goldendict": {"word": "स्वाहा", "pratipadika": "स्वाहा", "primary": "स्वाहा", "alternatives": []},
          "relevant_files": [
            {
              "path": "/tmp/vp.md",
              "vishvasa_rel": "vedAH_yajuH/static/ek/vishvAsa-prastutiH/01.md",
              "role": "विश्वास-प्रस्तुतिः",
              "git_status": "clean",
            },
            {
              "path": "/tmp/tk.md",
              "vishvasa_rel": "vedAH_yajuH/content/ek/sarva-prastutiH/01.md",
              "role": "सर्वाष् टीकाः / पद-पाठः",
              "git_status": "M",
            },
          ],
          "host_files_rel": ["vedAH_yajuH/content/ek/1.md"],
          "mula_preview": "",
          "existing_feedback": "Are you sure?!!",
          "decision": "pending",
        }
      ],
    }
    harness = (
      "const elems = {};\n"
      "const listeners = {};\n"
      "function makeEl(id) {\n"
      '  const val = id === "nInput" ? "3" : (id === "statusFilter" ? "pending" : (id.endsWith("Filter") ? "all" : ""));\n'
      "  const classes = new Set();\n"
      "  return {\n"
      "    id, value: val, textContent: '', innerHTML: '', checked: true, focused: false, style: {},\n"
      "    classList: {\n"
      "      toggle(c, f) { if (f === undefined ? !classes.has(c) : !!f) classes.add(c); else classes.delete(c); },\n"
      "      add(...cs) { cs.forEach(c => classes.add(c)); },\n"
      "      remove(...cs) { cs.forEach(c => classes.delete(c)); },\n"
      "      contains(c) { return classes.has(c); },\n"
      "    },\n"
      "    querySelectorAll(){ return []; }, scrollIntoView(){}, focus(){ this.focused = true; global.document.activeElement = this; }, blur(){ if (global.document.activeElement === this) global.document.activeElement = null; },\n"
      "  };\n"
      "}\n"
      "global.document = {\n"
      "  activeElement: null,\n"
      "  documentElement: { style: { setProperty(){} } },\n"
      "  getElementById(id) { if (!elems[id]) elems[id] = makeEl(id); return elems[id]; },\n"
      "  querySelectorAll() { return []; },\n"
      "  addEventListener(evt, fn) { listeners[evt] = fn; },\n"
      "};\n"
      "let reloadedCount = 0;\n"
      "global.window = { location: { reload() { reloadedCount += 1; } } };\n"
      "global.localStorage = { getItem(){ return null; }, setItem(){} };\n"
      "const fetchedCalls = [];\n"
      "let submitSeenStatus = '';\n"
      "global.fetch = async (url, opts) => { if (url === '/api/submit') submitSeenStatus = elems['scanSpinner']?.textContent || ''; fetchedCalls.push({ url, body: opts && opts.body }); return { ok: true, json: async () => ({ dir_path: '/tmp/ek', presets: [], default_n: 3, current_dir: '/tmp/ek', items: [], page: 1, total_pages: 1, filtered_total: 0, page_size: 25, item: null, summary: { total_items: 1, counts: { pending: 0, accept: 1, reject: 0, with_feedback: 0 }, files: [], marked_files: [] } }) }; };\n"
      + js.replace("init();", "")
      + f"\nconst data = {json.dumps(sample_data)};\n"
      + "latestSummary = data.summary;\n"
      + "currentItems = data.items;\n"
      + "focusedIdx = 0;\n"
      + "draftDecisions = { abc123: 'pending' };\n"
      + "renderSummary(data.summary);\n"
      + 'if (!elems["statPending"].innerHTML.includes("Alt+U") || elems["statPending"].innerHTML.includes("Alt+P")) throw new Error("statPending missing Alt+U hint: " + elems["statPending"].innerHTML);\n'
      + "renderCards(data);\n"
      + 'const out = elems["cardsContainer"].innerHTML;\n'
      + 'if (!out.includes("id=\\"card_0\\"") || !out.includes(\'<span class="inline-note">(टीका)</span>\') || out.includes("+++(टीका)+++") || !out.includes("sug-other") || !out.includes("inline-feedback-tag") || !out.includes("Reject") || !out.includes("Submit") || out.includes("Included in:")) {\n'
      + '  throw new Error("Unexpected rendered card markup: " + out);\n'
      + "}\n"
      + "function makeRadioLabel(val) {\n"
      + "  const lbl = makeEl('');\n"
      + "  const inp = { value: val, checked: false };\n"
      + "  lbl.querySelector = () => inp;\n"
      + "  lbl._inp = inp;\n"
      + "  return lbl;\n"
      + "}\n"
      + "const rgLblAccept = makeRadioLabel('accept');\n"
      + "const rgLblReject = makeRadioLabel('reject');\n"
      + 'elems["radioGroup_0"] = { querySelectorAll() { return [rgLblAccept, rgLblReject]; } };\n'
      + 'listeners["keydown"]({ key: "2", code: "Digit2", altKey: true, ctrlKey: false, metaKey: false, shiftKey: false, target: {}, preventDefault(){} });\n'
      + 'if (draftDecisions["abc123"] !== "reject" || !rgLblReject._inp.checked || !rgLblReject.classList.contains("sel-reject")) throw new Error("Alt+2 did not select reject");\n'
      + 'listeners["keydown"]({ key: "2", code: "Digit2", altKey: true, ctrlKey: false, metaKey: false, shiftKey: false, target: {}, preventDefault(){} });\n'
      + 'if (draftDecisions["abc123"] !== "pending" || rgLblAccept._inp.checked || rgLblReject._inp.checked || rgLblReject.classList.contains("sel-reject")) throw new Error("Second Alt+2 did not clear reject radio");\n'
      + 'listeners["keydown"]({ key: "2", code: "Digit2", altKey: true, ctrlKey: false, metaKey: false, shiftKey: false, target: {}, preventDefault(){} });\n'
      + 'if (draftDecisions["abc123"] !== "reject" || !rgLblReject._inp.checked) throw new Error("Third Alt+2 did not re-select reject");\n'
      + '(async () => {\n'
      + '  if (document.getElementById("statusFilter").value !== "pending") {\n'
      + '    throw new Error("Expected statusFilter to default to pending");\n'
      + '  }\n'
      + '  document.getElementById("statusFilter").value = "all";\n'
      + '  // Browser DOM initializes fbInput value from item existing_feedback\n'
      + '  elems["fbInput_abc123"] = makeEl("fbInput_abc123");\n'
      + '  elems["fbInput_abc123"].value = "Are you sure?!!";\n'
      + '  // Ctrl+Enter forces Accept + Submit even when radio was Reject\n'
      + '  listeners["keydown"]({ key: "Enter", altKey: false, ctrlKey: true, metaKey: false, shiftKey: false, target: { id: "fbInput_abc123", tagName: "INPUT" }, preventDefault(){} });\n'
      + '  await new Promise(r => setTimeout(r, 20));\n'
      + '  if (!fetchedCalls.length || fetchedCalls[0].url !== "/api/submit" || !fetchedCalls[0].body.includes(\'"decision":"accept"\')) {\n'
      + '    throw new Error("Ctrl+Enter did not Accept+Submit: " + JSON.stringify(fetchedCalls));\n'
      + '  }\n'
      + '  if (!submitSeenStatus.includes("Recording...") || (elems["scanSpinner"] && elems["scanSpinner"].textContent !== "")) {\n'
      + '    throw new Error("Expected Recording... during /api/submit and clear afterwards: " + JSON.stringify({ submitSeenStatus, after: elems["scanSpinner"]?.textContent }));\n'
      + '  }\n'
      + '  if (!collapsedCards["abc123"] || !elems["card_0"].outerHTML.includes(" collapsed")) {\n'
      + '    throw new Error("Card did not collapse after submit");\n'
      + '  }\n'
      + '  toggleCardCollapse(0, false);\n'
      + '  if (collapsedCards["abc123"] || elems["card_0"].outerHTML.includes(" collapsed")) {\n'
      + '    throw new Error("Card did not expand on toggleCardCollapse");\n'
      + '  }\n'
      + '  listeners["keydown"]({ key: "ArrowLeft", ctrlKey: false, altKey: false, metaKey: false, shiftKey: false, target: { tagName: "BODY" }, preventDefault(){} });\n'
      + '  if (!collapsedCards["abc123"] || !elems["card_0"].outerHTML.includes(" collapsed")) {\n'
      + '    throw new Error("ArrowLeft did not collapse focused card");\n'
      + '  }\n'
      + '  listeners["keydown"]({ key: "ArrowRight", ctrlKey: false, altKey: false, metaKey: false, shiftKey: false, target: { tagName: "BODY" }, preventDefault(){} });\n'
      + '  if (collapsedCards["abc123"] || elems["card_0"].outerHTML.includes(" collapsed")) {\n'
      + '    throw new Error("ArrowRight did not expand focused card");\n'
      + '  }\n'
      + '  listeners["keydown"]({ key: "1", code: "Digit1", altKey: true, ctrlKey: false, metaKey: false, shiftKey: false, target: {}, preventDefault(){} });\n'
      + '  if (draftDecisions["abc123"] !== "pending" || rgLblAccept._inp.checked || rgLblReject._inp.checked) throw new Error("Alt+1 while accept selected did not clear radio");\n'
      + '  listeners["keydown"]({ key: "1", code: "Digit1", altKey: true, ctrlKey: false, metaKey: false, shiftKey: false, target: {}, preventDefault(){} });\n'
      + '  if (draftDecisions["abc123"] !== "accept" || !rgLblAccept._inp.checked || !rgLblAccept.classList.contains("sel-accept")) throw new Error("Second Alt+1 did not select accept");\n'
      + '  listeners["keydown"]({ key: "3", code: "Digit3", altKey: true, ctrlKey: false, metaKey: false, shiftKey: false, target: {}, preventDefault(){} });\n'
      + '  if (!elems["fbInput_abc123"].focused) throw new Error("Alt+3 did not focus feedback input");\n'
      + '  listeners["keydown"]({ key: "Enter", altKey: false, ctrlKey: false, metaKey: false, shiftKey: false, target: { id: "fbInput_abc123", tagName: "INPUT" }, preventDefault(){} });\n'
  + '  await new Promise(r => setTimeout(r, 20));\n'
      + '  if (fetchedCalls.length < 2 || fetchedCalls[1].url !== "/api/submit") {\n'
      + '    throw new Error("Enter did not submit: " + JSON.stringify(fetchedCalls));\n'
      + '  }\n'
  + '  if (!out.includes("openItemFileInIdea(0)") || !out.includes("openItemFileInVscode(0)") || !out.includes("openRelevantFileInIdea(0, 1)") || !out.includes("openRelevantFileInVscode(0, 1)") || out.includes("openRelevantFileInIdea(0, 0)") || !out.includes(\'class="file-link"\') || !out.includes(\'class="vscode-link"\') || !out.includes("openItemGoldenDict(0, 0)") || !out.includes(\'id="ppTarget_abc123">\')) {\n'
  + '    throw new Error("Missing or duplicated editor/GoldenDict inline links in card: " + out);\n'
  + '  }\n'
  + '  if (!out.includes(\'class="file-tree-dir card-file-tree" open\') || !out.includes(\'<span class="file-tree-label">vedAH_yajuH/</span>\')) {\n'
  + '    throw new Error("Shared common path pair did not render as expanded 2-leaf tree: " + out);\n'
  + '  }\n'
  + '  if (out.split(">static/ek/vishvAsa-prastutiH/01.md</a>").length - 1 !== 1 || out.split(">content/ek/sarva-prastutiH/01.md</a>").length - 1 !== 1) {\n'
  + '    throw new Error("Expected each leaf link once in card tree: " + out);\n'
  + '  }\n'
  + '  const deepTreeOut = renderOneCardHtml(Object.assign({}, data.items[0], {\n'
  + '    rel_path: "vedAH_yajuH/static/01/001/vishvAsa-prastutiH/01_agnim.md",\n'
  + '    relevant_files: [\n'
  + '      { path: "/tmp/a.md", vishvasa_rel: "vedAH_yajuH/static/01/001/vishvAsa-prastutiH/01_agnim.md", role: "विश्वास-प्रस्तुतिः", git_status: "clean" },\n'
  + '      { path: "/tmp/b.md", vishvasa_rel: "vedAH_yajuH/static/01/001/sarvASh_TIkAH/01_agnim.md", role: "सर्वाष् टीकाः / पद-पाठः", git_status: "clean" },\n'
  + '    ],\n'
  + '  }), 0, 0);\n'
  + '  if (!deepTreeOut.includes(\'<span class="file-tree-label">vedAH_yajuH/static/01/001/</span>\') || !deepTreeOut.includes(">vishvAsa-prastutiH/01_agnim.md</a>") || !deepTreeOut.includes(">sarvASh_TIkAH/01_agnim.md</a>") || (deepTreeOut.match(/class="card-tree-leaf"/g) || []).length !== 2) {\n'
  + '    throw new Error("Deep shared path did not render 2-leaf tree: " + deepTreeOut);\n'
  + '  }\n'
  + '  const crossRepoOut = renderOneCardHtml(Object.assign({}, data.items[0], {\n'
  + '    vp_file: "/home/vvasuki/gitland/vishvAsa/vedAH_yajuH/static/taittirIyam/sArasvata-vibhAgaH/AraNyakam/Rk/vishvAsa-prastutiH/04_pitR-medhAdi/10_navamI-kRtyam/01_A_rohatAyur_jarasa~N.md",\n'
  + '    display_file: "/home/vvasuki/gitland/vishvAsa/vedAH_yajuH/static/taittirIyam/sArasvata-vibhAgaH/AraNyakam/Rk/vishvAsa-prastutiH/04_pitR-medhAdi/10_navamI-kRtyam/01_A_rohatAyur_jarasa~N.md",\n'
  + '    pp_file: "/home/vvasuki/gitland/vishvAsa/vedAH_Rk/static/shAkalam/saMhitA/sarvASh_TIkAH/10/018/06_A_rohatAyurjarasaM.md",\n'
  + '    rel_path: "vedAH_yajuH/static/taittirIyam/sArasvata-vibhAgaH/AraNyakam/Rk/vishvAsa-prastutiH/04_pitR-medhAdi/10_navamI-kRtyam/01_A_rohatAyur_jarasa~N.md",\n'
  + '    mula_preview: "आ रोहतायुः ...",\n'
  + '    relevant_files: [\n'
  + '      { path: "/home/vvasuki/gitland/vishvAsa/vedAH_yajuH/static/taittirIyam/sArasvata-vibhAgaH/AraNyakam/Rk/vishvAsa-prastutiH/04_pitR-medhAdi/10_navamI-kRtyam/01_A_rohatAyur_jarasa~N.md", vishvasa_rel: "vedAH_yajuH/static/taittirIyam/sArasvata-vibhAgaH/AraNyakam/Rk/vishvAsa-prastutiH/04_pitR-medhAdi/10_navamI-kRtyam/01_A_rohatAyur_jarasa~N.md", role: "विश्वास-प्रस्तुतिः", git_status: "clean" },\n'
  + '      { path: "/home/vvasuki/gitland/vishvAsa/vedAH_Rk/static/shAkalam/saMhitA/sarvASh_TIkAH/10/018/06_A_rohatAyurjarasaM.md", vishvasa_rel: "vedAH_Rk/static/shAkalam/saMhitA/sarvASh_TIkAH/10/018/06_A_rohatAyurjarasaM.md", role: "सर्वाष् टीकाः / पद-पाठः", git_status: "clean" },\n'
  + '    ],\n'
  + '  }), 0, 0);\n'
  + '  if (!crossRepoOut.includes(\'class="file-tree-dir card-file-tree" open\') || !crossRepoOut.includes(\'<span class="file-tree-label">vishvAsa/</span>\') || !crossRepoOut.includes(">vedAH_yajuH/static/taittirIyam/sArasvata-vibhAgaH/AraNyakam/Rk/vishvAsa-prastutiH/04_pitR-medhAdi/10_navamI-kRtyam/01_A_rohatAyur_jarasa~N.md</a>") || !crossRepoOut.includes(">vedAH_Rk/static/shAkalam/saMhitA/sarvASh_TIkAH/10/018/06_A_rohatAyurjarasaM.md</a>") || (crossRepoOut.match(/class="card-tree-leaf"/g) || []).length !== 2) {\n'
  + '    throw new Error("Cross-repo pair did not render expanded 2-leaf tree: " + crossRepoOut);\n'
  + '  }\n'
  + '  if (crossRepoOut.includes("mula-details") || crossRepoOut.includes("mula-box") || crossRepoOut.includes("<summary style=\\"cursor:pointer; color:var(--muted);\\">मूलम्</summary>")) {\n'
  + '    throw new Error("mUlam dropdown should be removed from cards: " + crossRepoOut);\n'
  + '  }\n'
  + '  const parRkOut = renderOneCardHtml(Object.assign({}, data.items[0], {\n'
  + '    parallel_rk_file: "/tmp/vedAH_Rk/static/shAkalam/saMhitA/vishvAsa-prastutiH/08/045/37_ko_nu.md",\n'
  + '    parallel_rk_rel: "vedAH_Rk/static/shAkalam/saMhitA/vishvAsa-prastutiH/08/045/37_ko_nu.md",\n'
  + '    parallel_rk_label: "शाकलम् (ऋक्)",\n'
  + '    parallel_rk_text: "को᳓ नु᳓ मर्या अ᳓मिथितः",\n'
  + '  }), 0, 0);\n'
  + '  if (!parRkOut.includes(\'class="parallel-rk-box"\') || !parRkOut.includes("समानान्तर-ऋक् · शाकलम् (ऋक्)") || !parRkOut.includes("को᳓ नु᳓ मर्या अ᳓मिथितः") || !parRkOut.includes("openParallelRkInEditor(0, \'vscode\')") || !parRkOut.includes("substituteCanonicalRk(0)") || !parRkOut.includes("Alt+X") || (parRkOut.match(/class="card-tree-leaf"/g) || []).length !== 2) {\n'
  + '    throw new Error("Parallel Rk block failed to render cleanly: " + parRkOut);\n'
  + '  }\n'
  + '  const singleFileOut = renderOneCardHtml(Object.assign({}, data.items[0], {\n'
  + '    rel_path: "repoA/01.md",\n'
  + '    pp_file: null,\n'
  + '    relevant_files: [\n'
  + '      { path: "/a/01.md", vishvasa_rel: "repoA/01.md", role: "विश्वास-प्रस्तुतिः", git_status: "clean" },\n'
  + '    ],\n'
  + '  }), 0, 0);\n'
  + '  if (singleFileOut.includes("card-file-tree")) throw new Error("Single-file card should not render card-file-tree: " + singleFileOut);\n'
  + '  await openItemFileInVscode(0);\n'
  + '  if (!fetchedCalls.some(c => c.url === "/api/open_in_vscode" && c.body && c.body.includes("/tmp/vp.md"))) {\n'
  + '    throw new Error("openItemFileInVscode did not POST /api/open_in_vscode: " + JSON.stringify(fetchedCalls));\n'
  + '  }\n'
  + '  const targetLineHtml = out.slice(out.indexOf(\'id="ppTarget_abc123">\'), out.indexOf(\'</div>\', out.indexOf(\'id="ppTarget_abc123">\')));\n'
  + '  if (!targetLineHtml.includes("openItemGoldenDict(0, 0)") || !targetLineHtml.includes(\'class="gd-inline"\')) {\n'
  + '    throw new Error("GoldenDict link not placed inside ppTarget line: " + targetLineHtml);\n'
  + '  }\n'
  + '  // Reload button reloads UI via window.location.reload()\n'
  + '  reloadUi();\n'
  + '  if (reloadedCount !== 1) throw new Error("reloadUi did not call window.location.reload()");\n'
  + '  // Alt+X invokes /api/substitute_rk for focused item with parallel_rk_file, and Ctrl+Z calls /api/undo_substitute\n'
  + '  const prevFetch = global.fetch;\n'
  + '  const subCalls = [];\n'
  + '  global.fetch = async (url, opts) => {\n'
  + '    subCalls.push({ url, body: opts && opts.body });\n'
  + '    if (url === "/api/substitute_rk") return { ok: true, json: async () => ({ backup_id: "sub_99", canonical_url: "/vedAH_Rk/shAkalam/saMhitA/vishvAsa-prastutiH/08/045/37_ko_nu.md", substituted_item_ids: ["abc123"], summary: data.summary }) };\n'
  + '    if (url === "/api/undo_substitute") return { ok: true, json: async () => ({ restored_item_ids: ["abc123"], focus_item_id: "abc123", summary: data.summary }) };\n'
  + '    return prevFetch(url, opts);\n'
  + '  };\n'
  + '  currentItems = [Object.assign({}, data.items[0], { parallel_rk_file: "/tmp/rk.md", parallel_rk_rel: "vedAH_Rk/static/shAkalam/saMhitA/vishvAsa-prastutiH/08/045/37_ko_nu.md", parallel_rk_text: "को᳓" })];\n'
  + '  focusedIdx = 0;\n'
  + '  listeners["keydown"]({ key: "x", code: "KeyX", altKey: true, ctrlKey: false, metaKey: false, shiftKey: false, target: { tagName: "BODY" }, preventDefault(){} });\n'
  + '  await new Promise(r => setTimeout(r, 20));\n'
  + '  if (!subCalls.some(c => c.url === "/api/substitute_rk" && c.body.includes(\'"item_id":"abc123"\'))) throw new Error("Alt+X did not invoke /api/substitute_rk: " + JSON.stringify(subCalls));\n'
  + '  listeners["keydown"]({ key: "z", code: "KeyZ", altKey: false, ctrlKey: true, metaKey: false, shiftKey: false, target: { tagName: "BODY" }, preventDefault(){} });\n'
  + '  await new Promise(r => setTimeout(r, 20));\n'
  + '  if (!subCalls.some(c => c.url === "/api/undo_substitute" && c.body.includes(\'"backup_id":"sub_99"\'))) throw new Error("Ctrl+Z after Alt+X did not invoke /api/undo_substitute: " + JSON.stringify(subCalls));\n'
  + '  global.fetch = prevFetch;\n'
  + '  // Ctrl+Z inside a text input must NOT hijack native text undo\n'
  + '  const lenBeforeTextUndo = fetchedCalls.length;\n'
  + '  listeners["keydown"]({ key: "z", ctrlKey: true, altKey: false, metaKey: false, shiftKey: false, target: { id: "fbInput_abc123", tagName: "INPUT", type: "text" }, preventDefault(){} });\n'
  + '  await new Promise(r => setTimeout(r, 20));\n'
  + '  if (fetchedCalls.length !== lenBeforeTextUndo) throw new Error("Ctrl+Z inside text input should not invoke card undo");\n'
  + '  // Ctrl+Z outside text input undoes the submitted accept -> restores pending\n'
  + '  listeners["keydown"]({ key: "z", ctrlKey: true, altKey: false, metaKey: false, shiftKey: false, target: { tagName: "BODY" }, preventDefault(){} });\n'
  + '  await new Promise(r => setTimeout(r, 20));\n'
  + '  const undoCall = fetchedCalls.find((c, ci) => ci >= lenBeforeTextUndo && c.url === "/api/submit");\n'
  + '  if (!undoCall || !undoCall.body.includes(\'"decision":"pending"\')) {\n'
  + '    throw new Error("Ctrl+Z did not restore previous pending decision: " + JSON.stringify(fetchedCalls));\n'
  + '  }\n'
  + '  // Ctrl+R rescans directory preserving view even when currentItems is empty\n'
  + '  document.getElementById("dirInput").value = "/tmp/ek";\n'
  + '  selectedFile = "/tmp/ek/1.md";\n'
  + '  currentPage = 3;\n'
  + '  const lenBeforeScan = fetchedCalls.length;\n'
  + '  listeners["keydown"]({ key: "r", ctrlKey: true, altKey: false, metaKey: false, shiftKey: false, target: { tagName: "BODY" }, preventDefault(){} });\n'
  + '  await new Promise(r => setTimeout(r, 20));\n'
  + '  const scanCall = fetchedCalls.find((c, ci) => ci >= lenBeforeScan && c.url === "/api/scan");\n'
  + '  if (!scanCall || selectedFile !== "/tmp/ek/1.md") {\n'
  + '    throw new Error("Ctrl+R did not rescan while preserving view: " + JSON.stringify(fetchedCalls));\n'
  + '  }\n'
  + '  // Status filter pills & Alt+U/A/R/W/L/0 shortcuts update statusFilter, query /api/items, and mark active pill\n'
  + '  for (const [st, activeId] of [["pending", "statPending"], ["accept", "statAccept"], ["reject", "statReject"], ["has_feedback", "statHold"], ["all", "statTotal"]]) {\n'
  + '    const before = fetchedCalls.length;\n'
  + '    await setStatusFilter(st);\n'
  + '    if (document.getElementById("statusFilter").value !== st) throw new Error("statusFilter mismatch for " + st);\n'
  + '    if (!document.getElementById(activeId).classList.contains("active")) throw new Error(activeId + " not active for " + st);\n'
  + '    const call = fetchedCalls.slice(before).find(c => c.url.startsWith("/api/items?"));\n'
  + '    if (!call || !call.url.includes("status_filter=" + st)) throw new Error("Missing status_filter in /api/items: " + JSON.stringify(call));\n'
  + '  }\n'
  + '  // Active card pair highlighting renders on card_0 and tracks j/k navigation\n'
  + '  const card0 = makeEl("card_0"); card0.classList.add("focused");\n'
  + '  const card1 = makeEl("card_1");\n'
  + '  document.querySelectorAll = (sel) => sel === "#cardsContainer > .card" ? [card0, card1] : [];\n'
  + '  currentItems = [data.items[0], Object.assign({}, data.items[0], { item_id: "def456" })];\n'
  + '  focusedIdx = 0;\n'
  + '  renderCards({ filtered_total: 2, page_size: 25 });\n'
  + '  const multiOut = elems["cardsContainer"].innerHTML;\n'
  + '  if (!multiOut.includes("active-badge") || !multiOut.includes(\'onfocusin="setFocused(0)"\') || !multiOut.includes(\'class="card dec-\' + (data.items[0].decision || "pending") + \' focused \')) {\n'
  + '    throw new Error("Active card pair missing focused highlight or badge: " + multiOut);\n'
  + '  }\n'
  + '  if (multiOut.split(\'id="card_1"\')[0].slice(-40).includes(" focused ")) {\n'
  + '    throw new Error("Inactive card_1 unexpectedly marked focused");\n'
  + '  }\n'
  + '  listeners["keydown"]({ key: "j", code: "KeyJ", altKey: false, ctrlKey: false, metaKey: false, shiftKey: false, target: { tagName: "BODY" }, preventDefault(){} });\n'
  + '  if (focusedIdx !== 1 || card0.classList.contains("focused") || !card1.classList.contains("focused")) {\n'
  + '    throw new Error("j did not move focused highlight to card_1");\n'
  + '  }\n'
  + '  // Collapsed cards show the correction in the bigger editor font (var(--dev-font-size))\n'
  + '  const vpItem = Object.assign({}, data.items[0], { item_id: "vpCol", vp_sug_old: "स्वाहा᳓", vp_sug_new: "स्वा᳓हा" });\n'
  + '  const ppItem = Object.assign({}, data.items[0], { item_id: "ppCol", vp_sug_old: "", vp_sug_new: "", pp_line_core: "- अ᳓पः → **अपः᳓** (*TS*-1)" });\n'
  + '  collapsedCards["vpCol"] = true; collapsedCards["ppCol"] = true;\n'
  + '  currentItems = [vpItem, ppItem];\n'
  + '  renderCards({ filtered_total: 2, page_size: 25 });\n'
  + '  const colOut = elems["cardsContainer"].innerHTML;\n'
  + '  if (!colOut.includes(\'class="collapse-correction"\') || !colOut.includes("स्वाहा᳓") || !colOut.includes("स्वा᳓हा") || !colOut.includes("अ᳓पः") || !colOut.includes("अपः᳓")) {\n'
  + '    throw new Error("Collapsed summary missing large-font correction preview: " + colOut);\n'
  + '  }\n'
  + '  // Alt+U / Alt+A / Alt+R / Alt+W / Alt+L work even when currentItems is empty\n'
  + '  currentItems = [];\n'
  + '  for (const [key, code, expected] of [["u", "KeyU", "pending"], ["a", "KeyA", "accept"], ["r", "KeyR", "reject"], ["w", "KeyW", "has_feedback"], ["l", "KeyL", "all"], ["0", "Digit0", "all"], ["u", "KeyU", "pending"]]) {\n'
  + '    const before = fetchedCalls.length;\n'
  + '    listeners["keydown"]({ key, code, altKey: true, ctrlKey: false, metaKey: false, shiftKey: false, target: { tagName: "BODY" }, preventDefault(){} });\n'
  + '    await new Promise(r => setTimeout(r, 10));\n'
  + '    if (document.getElementById("statusFilter").value !== expected) throw new Error("Alt+" + key + " did not set filter " + expected);\n'
  + '    const call = fetchedCalls.slice(before).find(c => c.url.startsWith("/api/items?"));\n'
  + '    if (!call || !call.url.includes("status_filter=" + expected)) throw new Error("Alt+" + key + " missing /api/items call");\n'
  + '  }\n'
  + '  // Ctrl+PageDown / Ctrl+PageUp navigate files in left pane even when currentItems is empty\n'
  + '  latestSummary = { files: [{ file_path: "/tmp/f1.md", rel_display: "f1.md", counts: { accepted: 0, rejected: 0, total: 1 } }, { file_path: "/tmp/f2.md", rel_display: "f2.md", counts: { accepted: 0, rejected: 0, total: 1 } }] };\n'
  + '  selectedFile = "";\n'
  + '  listeners["keydown"]({ key: "PageDown", code: "PageDown", altKey: false, ctrlKey: true, metaKey: false, shiftKey: false, target: { tagName: "BODY" }, preventDefault(){}, stopPropagation(){} });\n'
  + '  if (selectedFile !== "/tmp/f1.md") throw new Error("Ctrl+PageDown did not select first file: " + selectedFile);\n'
  + '  listeners["keydown"]({ key: "PageDown", code: "PageDown", altKey: false, ctrlKey: true, metaKey: false, shiftKey: false, target: { tagName: "BODY" }, preventDefault(){}, stopPropagation(){} });\n'
  + '  if (selectedFile !== "/tmp/f2.md") throw new Error("Ctrl+PageDown did not step to second file: " + selectedFile);\n'
  + '  listeners["keydown"]({ key: "PageDown", code: "PageDown", altKey: false, ctrlKey: true, metaKey: false, shiftKey: false, target: { tagName: "BODY" }, preventDefault(){}, stopPropagation(){} });\n'
  + '  if (selectedFile !== "/tmp/f2.md") throw new Error("Ctrl+PageDown wrapped unexpectedly at last file: " + selectedFile);\n'
  + '  listeners["keydown"]({ key: "PageUp", code: "PageUp", altKey: false, ctrlKey: true, metaKey: false, shiftKey: false, target: { tagName: "BODY" }, preventDefault(){}, stopPropagation(){} });\n'
  + '  if (selectedFile !== "/tmp/f1.md") throw new Error("Ctrl+PageUp did not step back to first file: " + selectedFile);\n'
  + '  listeners["keydown"]({ key: "PageUp", code: "PageUp", altKey: false, ctrlKey: true, metaKey: false, shiftKey: false, target: { tagName: "BODY" }, preventDefault(){}, stopPropagation(){} });\n'
  + '  if (selectedFile !== "") throw new Error("Ctrl+PageUp from first file did not return to Show All: " + selectedFile);\n'
  + '  // Pāṇini sūtra references link to ashtadhyayi.com/sutraani/a/p/n without false-matching Vedic refs\n'
  + '  const sutraHtml = formatPadapathaLineHtml("- आ᳓ → **आ** (गतिर्गतौ, पा॰ ८.१.७०, पा॰ ६.२.२, ६.१.१९३, *KS*-122) +++(पा॰ ८.१.१८–२३!!)+++");\n'
  + '  for (const expectUrl of ["https://ashtadhyayi.com/sutraani/8/1/70", "https://ashtadhyayi.com/sutraani/6/2/2", "https://ashtadhyayi.com/sutraani/6/1/193", "https://ashtadhyayi.com/sutraani/8/1/18", "https://ashtadhyayi.com/sutraani/8/1/23"]) {\n'
  + '    if (!sutraHtml.includes(\'href="\' + expectUrl + \'"\')) throw new Error("Missing ashtadhyayi.com link " + expectUrl + " in: " + sutraHtml);\n'
  + '  }\n'
  + '  const mixedHtml = formatPadapathaLineHtml("- वरे᳓भिः (तै.ब्रा. 3.2.1; *RV*-1/3 १०.३२.१; *MS*-1/3 २.९.१; पा.सू. 8.1.66)");\n'
  + '  if (!mixedHtml.includes(\'href="https://ashtadhyayi.com/sutraani/8/1/66"\') || mixedHtml.includes("3/2/1") || mixedHtml.includes("10/32/1") || mixedHtml.includes("2/9/1")) {\n'
  + '    throw new Error("Bad sūtra link filtering in: " + mixedHtml);\n'
  + '  }\n'
  + '  const vpNoteHtml = formatTextSegment("Note +++(पा॰ 8.1.70)+++ end");\n'
    "  if (!vpNoteHtml.includes('href=\"https://ashtadhyayi.com/sutraani/8/1/70\"')) throw new Error('Missing VP note sūtra link: ' + vpNoteHtml);\n"
    "  // LCP collapsible tree, active file highlight, Shift+PgDn/Up across multi-file cards, modifier class tracking\n"
    "  const treeHtml = renderPadaSvaraFileTreeHtml([\n"
    "    { file_path: '/repo/a/b/1.md', rel_display: 'a/b/1.md', git_label: 'clean', dirty: false, marked: false, counts: { accepted: 0, rejected: 0, total: 1, with_feedback: 0 } },\n"
    "    { file_path: '/repo/a/c/2.md', rel_display: 'a/c/2.md', git_label: 'M', dirty: true, marked: false, counts: { accepted: 0, rejected: 0, total: 2, with_feedback: 0 } },\n"
    "  ], '/repo/a/c/2.md');\n"
    "  if (!treeHtml.includes('file-tree-root') || !treeHtml.includes('>a<') || !treeHtml.includes('class=\"file-item active\"') || !treeHtml.includes('openSummaryFileInVscode(') || !treeHtml.includes('>[V]</a>')) {\n"
    "    throw new Error('pada_svara tree HTML missing LCP root, active highlight, or [V] link: ' + treeHtml);\n"
    "  }\n"
    "  latestSummary = { files: [\n"
    "    { file_path: '/repo/a/b/1.md', rel_display: 'a/b/1.md' },\n"
    "    { file_path: '/repo/a/c/2.md', rel_display: 'a/c/2.md' },\n"
    "  ] };\n"
    "  currentItems = [\n"
    "    { item_id: 'i1', vp_file: '/repo/a/b/1.md', rel_path: 'a/b/1.md' },\n"
    "    { item_id: 'i2', vp_file: '/repo/a/b/1.md', rel_path: 'a/b/1.md' },\n"
    "    { item_id: 'i3', vp_file: '/repo/a/c/2.md', rel_path: 'a/c/2.md' },\n"
    "  ];\n"
    "  focusedIdx = 0; selectedFile = '';\n"
    "  if (getActiveSidebarFilePath() !== '/repo/a/b/1.md') throw new Error('Expected active sidebar file 1.md');\n"
    "  // When summary.files lists paired sarvASh_TIkAH (pp_file) BEFORE vishvAsa-prastutiH (vp_file), vp_file must still win\n"
    "  latestSummary = { files: [\n"
    "    { file_path: '/vedAH_Rk/static/shAkalam/saMhitA/sarvASh_TIkAH/10/016/02_shRtaM_yadA.md', rel_display: 'vedAH_Rk/static/shAkalam/saMhitA/sarvASh_TIkAH/10/016/02_shRtaM_yadA.md' },\n"
    "    { file_path: '/vedAH_yajuH/static/taittirIyam/vishvAsa-prastutiH/20_shRtay.md', rel_display: 'vedAH_yajuH/static/taittirIyam/vishvAsa-prastutiH/20_shRtay.md' },\n"
    "  ] };\n"
    "  currentItems = [{ item_id: 'pair1', vp_file: '/vedAH_yajuH/static/taittirIyam/vishvAsa-prastutiH/20_shRtay.md', display_file: '/vedAH_yajuH/static/taittirIyam/vishvAsa-prastutiH/20_shRtay.md', pp_file: '/vedAH_Rk/static/shAkalam/saMhitA/sarvASh_TIkAH/10/016/02_shRtaM_yadA.md', rel_path: 'vedAH_yajuH/static/taittirIyam/vishvAsa-prastutiH/20_shRtay.md' }];\n"
    "  focusedIdx = 0; selectedFile = '';\n"
    "  if (getActiveSidebarFilePath() !== '/vedAH_yajuH/static/taittirIyam/vishvAsa-prastutiH/20_shRtay.md') throw new Error('Paired pp_file hijacked active sidebar highlight: ' + getActiveSidebarFilePath());\n"
    "  latestSummary = { files: [\n"
    "    { file_path: '/vedAH_Rk/static/shAkalam/saMhitA/sarvASh_TIkAH/10/016/02_shRtaM_yadA.md', rel_display: 'vedAH_Rk/static/shAkalam/saMhitA/sarvASh_TIkAH/10/016/02_shRtaM_yadA.md' },\n"
    "  ] };\n"
    "  if (getActiveSidebarFilePath() !== '/vedAH_Rk/static/shAkalam/saMhitA/sarvASh_TIkAH/10/016/02_shRtaM_yadA.md') throw new Error('Expected fallback to pp_file when only pp_file in summary');\n"
    "  latestSummary = { files: [\n"
    "    { file_path: '/repo/a/b/1.md', rel_display: 'a/b/1.md' },\n"
    "    { file_path: '/repo/a/c/2.md', rel_display: 'a/c/2.md' },\n"
    "  ] };\n"
    "  currentItems = [\n"
    "    { item_id: 'i1', vp_file: '/repo/a/b/1.md', rel_path: 'a/b/1.md' },\n"
    "    { item_id: 'i2', vp_file: '/repo/a/b/1.md', rel_path: 'a/b/1.md' },\n"
    "    { item_id: 'i3', vp_file: '/repo/a/c/2.md', rel_path: 'a/c/2.md' },\n"
    "  ];\n"
    "  focusedIdx = 0; selectedFile = '';\n"
    "  if (!stepMainFileGroup(1) || focusedIdx !== 2 || getActiveSidebarFilePath() !== '/repo/a/c/2.md') throw new Error('Shift+PgDn did not advance to 2.md group: ' + focusedIdx);\n"
    "  if (!stepMainFileGroup(-1) || focusedIdx !== 0) throw new Error('Shift+PgUp did not jump back to 1.md group: ' + focusedIdx);\n"
    "  currentItems = [{ item_id: 'i1', vp_file: '/repo/a/b/1.md', rel_path: 'a/b/1.md' }];\n"
    "  if (stepMainFileGroup(1) !== false) throw new Error('stepMainFileGroup must return false when only 1 file shown');\n"
    "  elems['searchInput'] = document.getElementById('searchInput');\n"
    "  elems['mainPane'] = document.getElementById('mainPane');\n"
    "  dirPresetsList = ['/home/vvasuki/gitland/vishvAsa/vedAH_yajuH/static', '/home/vvasuki/gitland/vishvAsa/vedAH_Rk/content'];\n"
    "  elems['dirInput'] = document.getElementById('dirInput');\n"
    "  elems['dirInput'].value = '/home/vvasuki/gitland/vishvAsa/vedAH_yajuH/static/taittirIyam';\n"
    "  elems['dirInput'].focus();\n"
    "  openDirSuggest({ filterByInput: false });\n"
    "  if (!isDirSuggestOpen() || !elems['dirSuggestMenu'].innerHTML.includes('vedAH_Rk/content')) throw new Error('dirSuggestMenu did not show presets on focus: ' + elems['dirSuggestMenu'].innerHTML);\n"
    "  listeners['keydown']({ key: 'Escape', altKey: false, ctrlKey: false, metaKey: false, shiftKey: false, target: elems['dirInput'], preventDefault(){}, stopPropagation(){} });\n"
    "  if (isDirSuggestOpen() || global.document.activeElement === elems['mainPane']) throw new Error('First Escape inside open dirSuggestMenu should close menu only');\n"
    "  elems['searchInput'].focus();\n"
    "  listeners['keydown']({ key: 'Escape', altKey: false, ctrlKey: false, metaKey: false, shiftKey: false, target: elems['searchInput'], preventDefault(){}, stopPropagation(){} });\n"
    "  if (global.document.activeElement !== elems['mainPane']) throw new Error('Escape did not return focus to mainPane');\n"
    "  // Right commit pane collapse toggle, Select all, Clear, and Commit + Push\n"
    "  global.alert = (msg) => { throw new Error('Unexpected alert: ' + msg); };\n"
    "  toggleCommitPane(true);\n"
    "  if (!elems['workspaceEl'].classList.contains('commit-collapsed') || elems['toggleCommitPaneBtn'].textContent !== '«') throw new Error('pada_svara toggleCommitPane(true) failed');\n"
    "  toggleCommitPane(false);\n"
    "  if (elems['workspaceEl'].classList.contains('commit-collapsed') || elems['toggleCommitPaneBtn'].textContent !== '»') throw new Error('pada_svara toggleCommitPane(false) failed');\n"
    "  const dirtyFilesFixture = [\n"
    "    { file_path: '/repo/a.md', rel_display: 'a.md', git_xy: ' M', git_label: 'M', dirty: true, marked: false, counts: { accepted: 1, rejected: 0, pending: 0, with_feedback: 0, total: 1 } },\n"
    "    { file_path: '/repo/b.md', rel_display: 'b.md', git_xy: '??', git_label: '??', dirty: true, marked: true, counts: { accepted: 0, rejected: 0, pending: 0, with_feedback: 0, total: 1 } },\n"
    "  ];\n"
    "  latestSummary = { total_items: 1, counts: { pending: 0, accept: 1, reject: 0, with_feedback: 0 }, marked_files: ['/repo/b.md'], files: dirtyFilesFixture };\n"
    "  const beforeKeyTextA = fetchedCalls.length;\n"
    "  listeners['keydown']({ key: 'a', code: 'KeyA', ctrlKey: true, altKey: false, metaKey: false, shiftKey: false, target: { tagName: 'TEXTAREA', id: 'commitMsg' }, preventDefault(){}, stopPropagation(){} });\n"
    "  if (fetchedCalls.slice(beforeKeyTextA).some(c => c.url === '/api/file_mark')) throw new Error('Ctrl+A inside textarea must not hijack commit file selection');\n"
    "  const beforeSelAll = fetchedCalls.length;\n"
    "  listeners['keydown']({ key: 'a', code: 'KeyA', ctrlKey: true, altKey: false, metaKey: false, shiftKey: false, target: { tagName: 'BODY' }, preventDefault(){}, stopPropagation(){} });\n"
    "  await new Promise(r => setTimeout(r, 15));\n"
    "  const markAllCall = fetchedCalls.slice(beforeSelAll).find(c => c.url === '/api/file_mark');\n"
    "  if (!markAllCall || !markAllCall.body.includes('/repo/a.md') || !markAllCall.body.includes('/repo/b.md') || !markAllCall.body.includes('\"marked\":true')) {\n"
    "    throw new Error('Ctrl+A did not batch mark all dirty files: ' + JSON.stringify(markAllCall));\n"
    "  }\n"
    "  latestSummary = { total_items: 1, counts: { pending: 0, accept: 1, reject: 0, with_feedback: 0 }, marked_files: ['/repo/a.md', '/repo/b.md'], files: dirtyFilesFixture.map(f => ({ ...f, marked: true })) };\n"
    "  document.getElementById('commitMsg').value = 'Commit and push';\n"
    "  const beforePush = fetchedCalls.length;\n"
    "  await commitMarked(true);\n"
    "  const pushCall = fetchedCalls.slice(beforePush).find(c => c.url === '/api/commit');\n"
    "  if (!pushCall || !pushCall.body.includes('\"push\":true')) throw new Error('commitMarked(true) did not pass push=true: ' + JSON.stringify(pushCall));\n"
    "  // Alt+Shift+1 Accept All acts on focused विश्वास-प्रस्तुतिः block next to Reject button, ignores search/dir text inputs, and Ctrl+Z restores batch\n"
    "  currentItems = [\n"
    "    Object.assign({}, data.items[0], { item_id: 'abc123', decision: 'pending', vp_block_pending_count: 2 }),\n"
    "    Object.assign({}, data.items[0], { item_id: 'otherBlk', decision: 'reject', cluster_idx: 1, vp_block_pending_count: 0 }),\n"
    "  ];\n"
    "  focusedIdx = 0;\n"
    "  renderCards({ filtered_total: 2, page_size: 25 });\n"
    "  const cardHtml = elems['cardsContainer'].innerHTML;\n"
    "  if (!cardHtml.includes('id=\"vpAcceptAllBtn_0\"') || !cardHtml.includes('✓ Accept All (2)')) throw new Error('Missing per-block Accept All (2) on card 0: ' + cardHtml);\n"
    "  if (!cardHtml.includes('id=\"vpAcceptAllBtn_1\"') || !cardHtml.split('id=\"vpAcceptAllBtn_1\"')[1].split('</button>')[0].includes('disabled')) throw new Error('Block 1 button should be disabled');\n"
    "  const subRow0 = cardHtml.split('class=\"submit-row\"')[1].split('</div>')[0];\n"
    "  if (!subRow0.includes('Submit') || !subRow0.includes('id=\"vpAcceptAllBtn_0\"') || subRow0.indexOf('Submit') > subRow0.indexOf('vpAcceptAllBtn_0')) throw new Error('Accept All button must sit in .submit-row right edge: ' + subRow0);\n"
    "  if (cardHtml.split('class=\"decision-row\"')[1].split('class=\"fb-row\"')[0].includes('vpAcceptAllBtn_') || cardHtml.split('class=\"vp-label\"')[1].split('</div>')[0].includes('vpAcceptAllBtn_')) throw new Error('Accept All button should only be in .submit-row');\n"
    "  elems['vpAcceptAllBtn_0'] = Object.assign(makeEl('vpAcceptAllBtn_0'), { disabled: false });\n"
    "  const beforeTextAltShift1 = fetchedCalls.length;\n"
    "  listeners['keydown']({ key: '!', code: 'Digit1', altKey: true, shiftKey: true, ctrlKey: false, metaKey: false, target: { tagName: 'INPUT', type: 'text', id: 'searchInput' }, preventDefault(){}, stopPropagation(){} });\n"
    "  if (fetchedCalls.slice(beforeTextAltShift1).some(c => c.url === '/api/accept_all')) throw new Error('Alt+Shift+1 inside searchInput must not trigger acceptAllInVpBlock');\n"
    "  const prevFetchForAcceptAll = global.fetch;\n"
    "  global.fetch = async (url, opts) => {\n"
    "    fetchedCalls.push({ url, body: opts?.body || '' });\n"
    "    if (url === '/api/accept_all') return { ok: true, json: async () => ({ touched: 2, previous_states: [{ item_id: 'abc123', decision: 'pending' }, { item_id: 'abc456', decision: 'pending' }], summary: latestSummary }) };\n"
    "    if (url === '/api/restore_decisions') return { ok: true, json: async () => ({ touched: 2, summary: latestSummary }) };\n"
    "    return { ok: true, json: async () => ({ total_items: 1, counts: { pending: 0, accept: 2, reject: 1, with_feedback: 0 }, files: [], marked_files: [], items: [], filtered_total: 0, page: 1, total_pages: 1, page_size: 25, summary: { total_items: 2, counts: { pending: 0, accept: 2, reject: 1, with_feedback: 0 }, files: [], marked_files: [] } }) };\n"
    "  };\n"
    "  const beforeAltShift1 = fetchedCalls.length;\n"
    "  draftDecisions['abc123'] = 'pending';\n"
    "  listeners['keydown']({ key: '!', code: 'Digit1', altKey: true, shiftKey: true, ctrlKey: false, metaKey: false, target: { tagName: 'BODY' }, preventDefault(){}, stopPropagation(){} });\n"
    "  await new Promise(r => setTimeout(r, 20));\n"
    "  const accAllCall = fetchedCalls.slice(beforeAltShift1).find(c => c.url === '/api/accept_all');\n"
    "  if (!accAllCall || !accAllCall.body.includes('\"item_id\":\"abc123\"')) throw new Error('Alt+Shift+1 did not call /api/accept_all for focused block item: ' + JSON.stringify(accAllCall));\n"
    "  if (draftDecisions['abc123'] === 'accept') throw new Error('Alt+Shift+1 must not toggle single-card Alt+1 radio');\n"
    "  const beforeBatchUndo = fetchedCalls.length;\n"
    "  listeners['keydown']({ key: 'z', code: 'KeyZ', ctrlKey: true, altKey: false, metaKey: false, shiftKey: false, target: { tagName: 'BODY' }, preventDefault(){}, stopPropagation(){} });\n"
    "  await new Promise(r => setTimeout(r, 20));\n"
    "  const restoreCall = fetchedCalls.slice(beforeBatchUndo).find(c => c.url === '/api/restore_decisions');\n"
    "  global.fetch = prevFetchForAcceptAll;\n"
    "  if (!restoreCall || !restoreCall.body.includes('abc123') || !restoreCall.body.includes('abc456')) throw new Error('Ctrl+Z after Alt+Shift+1 did not restore block batch: ' + JSON.stringify(restoreCall));\n"
    "})().catch(err => { console.error(err); process.exit(1); });\n"
    )
    assert ".sutra-link {" in review_gui._RENDERED_HTML
    assert "presetSelect" not in review_gui._RENDERED_HTML
    assert 'list="dirPresets"' in review_gui._RENDERED_HTML and '<datalist id="dirPresets">' in review_gui._RENDERED_HTML
    for cid in ('id="commitPaneEl"', 'id="toggleCommitPaneBtn"', 'id="commitCollapsedRail"', 'id="selectAllCommitBtn"', 'id="clearCommitSelBtn"', 'id="commitBtn"', 'id="commitPushBtn"'):
      assert cid in review_gui._RENDERED_HTML, f"Missing {cid} in pada_svara GUI HTML"
    hdr_html = review_gui._RENDERED_HTML.split("<header>", 1)[1].split("</header>", 1)[0]
    row1_html, row2_html = hdr_html.split("</div>\n  <div class=\"row\">", 1)
    for pid in ('id="dirInput"', 'id="statTotal"', 'id="statPending"', 'id="statAccept"', 'id="statReject"', 'id="statHold"'):
      assert pid in row1_html, f"Expected {pid} in header row 1"
    for pid in ('id="nInput"', 'id="refreshBtn"', 'id="fontPxInput"', 'id="scanSpinner"'):
      assert pid in row2_html, f"Expected {pid} in header row 2"
    n_idx = row2_html.index('id="nInput"')
    ref_idx = row2_html.index('id="refreshBtn"')
    font_idx = row2_html.index('id="fontPxInput"')
    assert n_idx < ref_idx < font_idx
    assert '<main id="mainPane" tabindex="-1">' in review_gui._RENDERED_HTML
    assert 'padding: 14px 0;' in review_gui._RENDERED_HTML
    assert 'id="dirSuggestMenu"' in review_gui._RENDERED_HTML
    assert '<option value="pending" selected>' in review_gui._RENDERED_HTML
    assert "Alt+P" not in review_gui._RENDERED_HTML and "KeyP" not in review_gui._RENDERED_HTML
    assert 'id="statPending"' in review_gui._RENDERED_HTML and "setStatusFilter('pending')" in review_gui._RENDERED_HTML
    assert ".card.focused {" in review_gui._RENDERED_HTML
    assert ".card.focused .active-badge { display: inline-flex; }" in review_gui._RENDERED_HTML
    assert ".collapse-correction {" in review_gui._RENDERED_HTML
    assert "font-size: var(--dev-font-size);" in review_gui._RENDERED_HTML.split(".collapse-correction {")[1].split("}")[0]
    assert "background: var(--accent-soft);" in review_gui._RENDERED_HTML
    shortcut_line = review_gui._RENDERED_HTML.split('id="shortcutFooter"')[1].split('</div>')[0]
    assert "<strong>Alt+U</strong>" in shortcut_line and "<strong>Ctrl+R</strong>" in shortcut_line and "<strong>Ctrl+A</strong>" in shortcut_line and "<strong>Alt+Shift+1</strong> Accept all in block" in shortcut_line
    assert 'id="vpAcceptAllBtn_' in review_gui._RENDERED_HTML and 'acceptAllInVpBlock(' in review_gui._RENDERED_HTML and 'id="acceptAllBtn"' not in review_gui._RENDERED_HTML and 'Ctrl+1' not in review_gui._RENDERED_HTML
    assert "mula-details" not in review_gui._RENDERED_HTML and ".mula-box" not in review_gui._RENDERED_HTML
    assert 'Select <u class="sc-key sc-ctrl">A</u>ll' in review_gui._RENDERED_HTML
    assert "#shortcutFooter strong" in review_gui._RENDERED_HTML
    assert "main::-webkit-scrollbar" in review_gui._RENDERED_HTML and ".pane-scroll::-webkit-scrollbar" in review_gui._RENDERED_HTML and "aside.commit-pane::-webkit-scrollbar" in review_gui._RENDERED_HTML and "scrollbar-gutter: stable" in review_gui._RENDERED_HTML
    assert 'id="fileList" class="pane-scroll"' in review_gui._RENDERED_HTML
    assert 'id="markedFilesList" class="pane-scroll"' in review_gui._RENDERED_HTML
    run_js = tmp_path / "run_render.js"
    run_js.write_text(harness, encoding="utf-8")
    subprocess.check_call(["node", str(run_js)])


def test_open_in_intellij_endpoint_and_line_resolution(tmp_path: Path, monkeypatch):
  from fastapi.testclient import TestClient
  from pada_svara import review_gui

  target = tmp_path / "09_mA_te.md"
  target.write_text(
    '+++\ntitle = "०९ मा ते"\n+++\n**मा᳓** ते गृहे᳓\nअन्य᳓त्र **[[व᳓धिष्ठा|वधिष्ठा]]**\n',
    encoding="utf-8",
  )

  launched: list[list[str]] = []
  monkeypatch.setattr(review_gui, "_resolve_idea_binary", lambda: "/usr/local/bin/idea-mock")
  monkeypatch.setattr(review_gui.subprocess, "Popen", lambda cmd, **kw: launched.append(list(cmd)))

  client = TestClient(review_gui.create_app(cache_dir=str(tmp_path / "cache")))

  r1 = client.post("/api/open_in_idea", json={"file_path": str(target), "needle": "[[व᳓धिष्ठा|वधिष्ठा]]"})
  assert r1.status_code == 200
  d1 = r1.json()
  assert d1["ok"] is True and d1["line"] == 5
  assert launched[-1] == ["/usr/local/bin/idea-mock", "--line", "5", str(target.resolve())]

  r2 = client.post("/api/open_in_idea", json={"file_path": str(target), "line": 4})
  assert r2.status_code == 200
  assert r2.json()["line"] == 4
  assert launched[-1] == ["/usr/local/bin/idea-mock", "--line", "4", str(target.resolve())]

  r_missing = client.post("/api/open_in_idea", json={"file_path": str(tmp_path / "nope.md")})
  assert r_missing.status_code == 404


def test_open_in_vscode_endpoint_and_line_resolution(tmp_path: Path, monkeypatch):
  from fastapi.testclient import TestClient
  from pada_svara import review_gui

  target = tmp_path / "09_mA_te.md"
  target.write_text(
    '+++\ntitle = "०९ मा ते"\n+++\n**मा᳓** ते गृहे᳓\nअन्य᳓त्र **[[व᳓धिष्ठा|वधिष्ठा]]**\n',
    encoding="utf-8",
  )

  launched: list[list[str]] = []
  monkeypatch.setattr(review_gui, "_resolve_vscode_binary", lambda: "/usr/bin/code-mock")
  monkeypatch.setattr(review_gui.subprocess, "Popen", lambda cmd, **kw: launched.append(list(cmd)))

  client = TestClient(review_gui.create_app(cache_dir=str(tmp_path / "cache")))

  r1 = client.post("/api/open_in_vscode", json={"file_path": str(target), "needle": "[[व᳓धिष्ठा|वधिष्ठा]]"})
  assert r1.status_code == 200
  d1 = r1.json()
  assert d1["ok"] is True and d1["line"] == 5
  assert launched[-1] == ["/usr/bin/code-mock", "--goto", f"{target.resolve()}:5"]

  r2 = client.post("/api/open_in_vscode", json={"file_path": str(target), "line": 4})
  assert r2.status_code == 200
  assert r2.json()["line"] == 4
  assert launched[-1] == ["/usr/bin/code-mock", "--goto", f"{target.resolve()}:4"]

  r3 = client.post("/api/open_in_vscode", json={"file_path": str(target)})
  assert r3.status_code == 200
  assert r3.json()["line"] is None
  assert launched[-1] == ["/usr/bin/code-mock", str(target.resolve())]

  r_missing = client.post("/api/open_in_vscode", json={"file_path": str(tmp_path / "nope.md")})
  assert r_missing.status_code == 404


def test_open_in_goldendict_and_pratipadika_lookup(tmp_path: Path, monkeypatch):
  from doc_curation.sanskrit.accent import shatapatha_solver as ss
  from fastapi.testclient import TestClient
  from pada_svara import review, review_gui

  if ss.get_vidyut_kosha() is not None:
    gd_sup = review.resolve_goldendict_lookup("- सुपेश᳓सा (*TS*-0/1)")
    assert gd_sup["pratipadika"] == "सुपेशस्"
    assert gd_sup["primary"] == "सुपेशस्"
    assert "सुपेशसा" in gd_sup["alternatives"]

    gd_jiv = review.resolve_goldendict_lookup("- जी᳓वताम् (शतृ)")
    assert gd_jiv["pratipadika"] == "जीवत्"
    assert "जीवताम्" in gd_jiv["alternatives"]

    gd_dirgha = review.resolve_goldendict_lookup("- दीर्घायुः᳓ → **दीर्घ᳓-आयुः** (*RV*-2)")
    assert gd_dirgha["pratipadika"] in ("दीर्घायु", "दीर्घायुस्")

  # Verify graceful fallback when Vidyut Kosha data is unavailable (e.g., clean CI runner)
  with monkeypatch.context() as mp:
    mp.setattr(ss, "get_vidyut_kosha", lambda: None)
    review.resolve_goldendict_lookup.cache_clear()
    fb_sup = review.resolve_goldendict_lookup("- सुपेश᳓सा (*TS*-0/1)")
    assert fb_sup["pratipadika"] == ""
    assert fb_sup["word"] == "सुपेशसा"
    assert fb_sup["primary"] == "सुपेशसा"

    fb_jiv = review.resolve_goldendict_lookup("- जी᳓वताम् (शतृ)")
    assert fb_jiv["primary"] == "जीवताम्"

    fb_dirgha = review.resolve_goldendict_lookup("- दीर्घायुः᳓ → **दीर्घ᳓-आयुः** (*RV*-2)")
    assert fb_dirgha["primary"] == "दीर्घायुः"
  review.resolve_goldendict_lookup.cache_clear()

  launched: list[list[str]] = []
  monkeypatch.setattr(review_gui, "_resolve_goldendict_binary", lambda: "/usr/bin/goldendict-mock")
  monkeypatch.setattr(review_gui.subprocess, "Popen", lambda cmd, **kw: launched.append(list(cmd)))

  client = TestClient(review_gui.create_app(cache_dir=str(tmp_path / "cache")))
  resp = client.post("/api/open_in_goldendict", json={"word": "जी᳓वत्"})
  assert resp.status_code == 200
  data = resp.json()
  assert data["ok"] is True and data["word"] == "जीवत्"
  assert launched[-1] == ["/usr/bin/goldendict-mock", "जीवत्"]

  bad = client.post("/api/open_in_goldendict", json={"word": "   "})
  assert bad.status_code == 400


def test_kill_other_pada_svara_servers_and_main_order(tmp_path: Path, monkeypatch):
  import sys
  import time
  from pada_svara import review_gui

  assert review_gui._is_matching_server_cmdline(["/venv/bin/python", "/repo/pada_svara/__main__.py", "--dir", "/x"]) is True
  assert review_gui._is_matching_server_cmdline(["/venv/bin/python", "-m", "pada_svara"]) is True
  assert review_gui._is_matching_server_cmdline(["/venv/bin/pada_svara", "--no-browser"]) is True
  assert review_gui._is_matching_server_cmdline(["/venv/bin/python", "/repo/pada_svara/__main__.py", "--help"]) is False
  assert review_gui._is_matching_server_cmdline(["/venv/bin/python", "/venv/bin/local-diff-san", "/tmp/pada_svara/__main__.py"]) is False
  assert review_gui._is_matching_server_cmdline(["bash", "-c", "pada_svara"]) is False

  # Test standalone fallback path with a real subprocess
  dummy_srv = tmp_path / "_diff_san_test_ps_srv.py"
  ready = tmp_path / "ps_ready.flag"
  dummy_srv.write_text(
    "import signal, sys, time\n"
    "open(sys.argv[1], 'w').write('ok')\n"
    "signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))\n"
    "while True: time.sleep(0.2)\n",
    encoding="utf-8",
  )
  proc = subprocess.Popen([sys.executable, str(dummy_srv), str(ready)])
  try:
    deadline = time.monotonic() + 5.0
    while not ready.exists() and time.monotonic() < deadline:
      time.sleep(0.05)
    assert ready.exists()
    killed = review_gui._kill_other_pada_svara_servers(
      entry_names=("_diff_san_test_ps_srv.py",),
      module_names=(),
      script_suffixes=(str(dummy_srv),),
      iter_cmdlines_fn=lambda: [(proc.pid, [sys.executable, str(dummy_srv), str(ready)])],
    )
    assert proc.pid in killed
    assert proc.wait(timeout=2) is not None
  finally:
    if proc.poll() is None:
      proc.kill()
      proc.wait(timeout=2)

  from fastapi.testclient import TestClient
  import http.server
  import json as _json
  import threading as _threading

  presets_data = TestClient(review_gui.create_app(cache_dir=str(tmp_path / "cache_presets"))).get("/api/presets").json()
  assert presets_data["app"] == "pada_svara"
  assert "scan_version" in presets_data and presets_data["has_active_ui"] is False

  with monkeypatch.context() as mp:
    mp.setenv("DIFF_SAN_SERVER_REGISTRY_DIR", str(tmp_path / "ps_reg_empty"))
    mp.setattr(review_gui, "_probe_running_server", lambda *a, **kw: None)
    calls: list[str] = []
    mp.setattr(review_gui, "_kill_other_pada_svara_servers", lambda: calls.append("kill") or [])
    mp.setattr(review_gui, "_find_free_port", lambda p: calls.append("port") or p)
    mp.setattr(review_gui.uvicorn, "run", lambda *a, **kw: calls.append("run"))
    assert review_gui.main(["--no-browser", "--port", "18765"]) == 0
    assert calls == ["kill", "port", "run"]
    calls.clear()
    assert review_gui.main(["--restart", "--no-browser", "--port", "18765"]) == 0
    assert calls == ["kill", "port", "run"]

  captured_scans: list[dict] = []

  class _MockPSHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
      if self.path == "/api/presets":
        body = _json.dumps({"app": "pada_svara", "presets": [], "default_n": 3, "current_dir": "", "scan_version": 0, "has_active_ui": False}).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        return
      self.send_response(404)
      self.end_headers()

    def do_POST(self):
      if self.path == "/api/scan":
        n = int(self.headers.get("Content-Length") or "0")
        captured_scans.append(_json.loads(self.rfile.read(n).decode("utf-8")))
        body = _json.dumps({"dir_path": str(tmp_path), "total_items": 0, "scan_version": 1}).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        return
      self.send_response(404)
      self.end_headers()

    def log_message(self, *args):
      return

  ps_httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _MockPSHandler)
  ps_th = _threading.Thread(target=ps_httpd.serve_forever, daemon=True)
  ps_th.start()
  try:
    assert review_gui._find_free_port(ps_httpd.server_address[1]) != ps_httpd.server_address[1]
    reuse_calls: list[str] = []
    with monkeypatch.context() as mp:
      mp.setenv("DIFF_SAN_SERVER_REGISTRY_DIR", str(tmp_path / "ps_reg_live"))
      mp.setattr(review_gui, "_kill_other_pada_svara_servers", lambda: reuse_calls.append("kill") or [])
      mp.setattr(review_gui.uvicorn, "run", lambda *a, **kw: reuse_calls.append("run"))
      assert review_gui.main(["--dir", str(tmp_path), "--port", str(ps_httpd.server_address[1])]) == 0
      assert reuse_calls == []
      assert captured_scans == [{"dir_path": str(tmp_path.resolve()), "open_browser_if_idle": True}]
  finally:
    ps_httpd.shutdown()
    ps_httpd.server_close()


def test_scan_resolves_parallel_canonical_rk_and_filters_noncanonical(tmp_path: Path):
  from fastapi.testclient import TestClient
  from pada_svara import review, review_gui

  rk_vp = tmp_path / "vedAH_Rk" / "static" / "shAkalam" / "saMhitA" / "vishvAsa-prastutiH" / "08" / "045" / "37_ko_nu.md"
  rk_vp.parent.mkdir(parents=True)
  rk_vp.write_text("+++\ntitle = \"37\"\n+++\nको᳓ नु᳓ मर्या अ᳓मिथितः\n", encoding="utf-8")

  rk_tk = tmp_path / "vedAH_Rk" / "static" / "shAkalam" / "saMhitA" / "sarvASh_TIkAH" / "08" / "045" / "37_ko_nu.md"
  rk_tk.parent.mkdir(parents=True)
  rk_tk.write_text(
    "+++\ntitle = \"37\"\n+++\n<details><summary>पद-पाठः (यान्त्रिकः - तैत्तिरीयारण्यकम् - 1/1 व्यत्यस्त-स्वराः)</summary>\n\n"
    "- नु → **नु᳓** (*RV*-1)\n"
    "</details>\n",
    encoding="utf-8",
  )

  ta_host = tmp_path / "vedAH_yajuH" / "content" / "taittirIyam" / "sArasvata-vibhAgaH" / "AraNyakam" / "sarva-prastutiH" / "01" / "03.md"
  ta_host.parent.mkdir(parents=True)
  ta_host.write_text(
    "+++\ntitle = \"03\"\n+++\n"
    "<details open><summary>विश्वास-प्रस्तुतिः - ऋक् (1/1 व्यत्यस्त-स्वराः)</summary>\n\n"
    "को᳓ [[नु|नु᳓]] मर्या\n"
    "</details>\n\n"
    "<div class=\"js_include collapsed\" title=\"सर्वाष् टीकाः\" url=\"/vedAH_Rk/shAkalam/saMhitA/sarvASh_TIkAH/08/045/37_ko_nu.md\">\n"
    "<details><summary>पद-पाठः (यान्त्रिकः - तैत्तिरीयारण्यकम् - 1/1 व्यत्यस्त-स्वराः)</summary>\n\n"
    "- नु → **नु᳓** (*RV*-1)\n"
    "</details>\n"
    "</div>\n",
    encoding="utf-8",
  )

  # Negative control: TA static Rk sibling must NOT be treated as canonically accented
  ta_static_vp = tmp_path / "vedAH_yajuH" / "static" / "taittirIyam" / "sArasvata-vibhAgaH" / "AraNyakam" / "Rk" / "vishvAsa-prastutiH" / "01" / "01.md"
  ta_static_vp.parent.mkdir(parents=True)
  ta_static_vp.write_text("+++\ntitle = \"01\"\n+++\nअ᳓ग्निम्\n", encoding="utf-8")
  ta_static_tk = tmp_path / "vedAH_yajuH" / "static" / "taittirIyam" / "sArasvata-vibhAgaH" / "AraNyakam" / "Rk" / "sarvASh_TIkAH" / "01" / "01.md"
  ta_static_tk.parent.mkdir(parents=True)
  ta_static_tk.write_text("<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n- अ᳓ग्निम्\n</details>\n", encoding="utf-8")

  ks_host = tmp_path / "vedAH_yajuH" / "content" / "kAThakam" / "saMhitA" / "01" / "02.md"
  ks_host.parent.mkdir(parents=True)
  ks_host.write_text(
    "+++\ntitle = \"02\"\n+++\n"
    "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n"
    "[[अग्निम्|अ᳓ग्निम्]]\n"
    "</details>\n"
    "<div class=\"js_include collapsed\" title=\"सर्वाष् टीकाः\" url=\"/vedAH_yajuH/taittirIyam/sArasvata-vibhAgaH/AraNyakam/Rk/sarvASh_TIkAH/01/01.md\">\n"
    "<details><summary>पद-पाठः (यान्त्रिकः - काठकम्)</summary>\n\n- अग्निम् → **अ᳓ग्निम्**\n</details>\n"
    "</div>\n",
    encoding="utf-8",
  )

  # Fallback RV-8.45.37 reference in local padapatha resolves vedAH_Rk vishvAsa-prastutiH too
  rv_ref_host = tmp_path / "vedAH_yajuH" / "content" / "maitrAyaNIyam" / "saMhitA" / "01" / "04.md"
  rv_ref_host.parent.mkdir(parents=True)
  rv_ref_host.write_text(
    "+++\ntitle = \"04\"\n+++\n"
    "<details open><summary>विश्वास-प्रस्तुतिः - ऋक्</summary>\n\n"
    "को᳓ [[नु|नु᳓]]\n"
    "</details>\n"
    "<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n"
    "(Non-differing pada-s from the almost identical RV-8.45.37)\n\n"
    "- नु → **नु᳓** (*RV*-1)\n"
    "</details>\n",
    encoding="utf-8",
  )

  d_ta = review.scan_directory(str(ta_host.parent))
  assert len(d_ta["items"]) == 1
  it_ta = d_ta["items"][0]
  assert it_ta.parallel_rk_file == str(rk_vp)
  assert it_ta.parallel_rk_label == "शाकलम् (ऋक्)"
  assert it_ta.parallel_rk_text == "को᳓ नु᳓ मर्या अ᳓मिथितः"
  assert len(it_ta.relevant_files) == 2

  d_ks = review.scan_directory(str(ks_host.parent))
  assert len(d_ks["items"]) == 1
  assert d_ks["items"][0].parallel_rk_file is None
  assert d_ks["items"][0].parallel_rk_text == ""

  d_ms = review.scan_directory(str(rv_ref_host.parent))
  assert len(d_ms["items"]) == 1
  assert d_ms["items"][0].parallel_rk_file == str(rk_vp)
  assert d_ms["items"][0].parallel_rk_text == "को᳓ नु᳓ मर्या अ᳓मिथितः"

  client = TestClient(review_gui.create_app(str(ta_host.parent), cache_dir=str(tmp_path / "cache_par")))
  api_item = client.get("/api/items").json()["items"][0]
  assert api_item["parallel_rk_rel"] == "vedAH_Rk/static/shAkalam/saMhitA/vishvAsa-prastutiH/08/045/37_ko_nu.md"
  assert api_item["parallel_rk_label"] == "शाकलम् (ऋक्)"
  assert api_item["parallel_rk_text"] == "को᳓ नु᳓ मर्या अ᳓मिथितः"

  # Test /api/substitute_rk replaces inline विश्वास-प्रस्तुतिः block with canonical prefilled js_include & undo restores it cleanly
  ta_orig_with_h2 = ta_host.read_text(encoding="utf-8").replace("<details open>", "## ०१ मन्त्राः\n\n<details open>", 1)
  ta_host.write_text(ta_orig_with_h2, encoding="utf-8")
  client2 = TestClient(review_gui.create_app(str(ta_host.parent), cache_dir=str(tmp_path / "cache_sub")))
  sub_item = client2.get("/api/items").json()["items"][0]
  sub_resp = client2.post("/api/substitute_rk", json={"item_id": sub_item["item_id"], "sync_prefills": True})
  assert sub_resp.status_code == 200, sub_resp.text
  sub_data = sub_resp.json()
  assert sub_data["canonical_url"] == "/vedAH_Rk/shAkalam/saMhitA/vishvAsa-prastutiH/08/045/37_ko_nu.md"
  assert sub_data["substituted_item_ids"] == [sub_item["item_id"]]
  ta_after = ta_host.read_text(encoding="utf-8")
  assert 'url="/vedAH_Rk/shAkalam/saMhitA/vishvAsa-prastutiH/08/045/37_ko_nu.md"' in ta_after
  assert 'title="विश्वास-प्रस्तुतिः"' in ta_after and 'newlevelforh1="3"' in ta_after
  assert "<h3>विश्वास-प्रस्तुतिः …{Loading}…</h3>" in ta_after
  assert "को᳓ नु᳓ मर्या अ᳓मिथितः" in ta_after
  assert "[[" not in ta_after
  assert client2.get("/api/items").json()["filtered_total"] == 0
  # Substituted file stays visible in sidebar summary & rescanning finds 0 suggestions
  assert any(f["file_path"] == str(ta_host) for f in sub_data["summary"]["files"])
  assert len(review.scan_directory(str(ta_host.parent))["items"]) == 0
  assert "nu᳓" in rk_tk.read_text(encoding="utf-8") or "नु᳓" in rk_tk.read_text(encoding="utf-8")

  undo_resp = client2.post("/api/undo_substitute", json={"backup_id": sub_data["backup_id"], "sync_prefills": True})
  assert undo_resp.status_code == 200, undo_resp.text
  assert ta_host.read_text(encoding="utf-8") == ta_orig_with_h2
  assert client2.get("/api/items").json()["filtered_total"] == 1

  # Negative check: substituting item without parallel canonical Rk fails with 400
  ks_client = TestClient(review_gui.create_app(str(ks_host.parent), cache_dir=str(tmp_path / "cache_ks")))
  ks_id = ks_client.get("/api/items").json()["items"][0]["item_id"]
  assert ks_client.post("/api/substitute_rk", json={"item_id": ks_id}).status_code == 400

  # Test substituting inside a static /vishvAsa-prastutiH/ file uses includetitle="false" without title
  st_vp = tmp_path / "vedAH_yajuH" / "static" / "taittirIyam" / "sArasvata-vibhAgaH" / "AraNyakam" / "Rk" / "vishvAsa-prastutiH" / "08" / "03.md"
  st_vp.parent.mkdir(parents=True)
  st_vp.write_text("+++\ntitle = \"03\"\n+++\nको᳓ [[नु|नु᳓]] मर्या\n", encoding="utf-8")
  st_host = tmp_path / "vedAH_yajuH" / "content" / "taittirIyam" / "sArasvata-vibhAgaH" / "AraNyakam" / "sarva-prastutiH" / "02" / "host.md"
  st_host.parent.mkdir(parents=True)
  st_host.write_text(
    "+++\ntitle = \"h\"\n+++\n"
    "<div class=\"js_include\" title=\"विश्वास-प्रस्तुतिः\" newlevelforh1=\"2\" url=\"/vedAH_yajuH/taittirIyam/sArasvata-vibhAgaH/AraNyakam/Rk/vishvAsa-prastutiH/08/03.md\">\n"
    "<details open><summary><h2>विश्वास-प्रस्तुतिः …{Loading}…</h2></summary>\nको᳓ [[नु|नु᳓]] मर्या\n</details>\n</div>\n"
    "<div class=\"js_include collapsed\" title=\"सर्वाष् टीकाः\" url=\"/vedAH_Rk/shAkalam/saMhitA/sarvASh_TIkAH/08/045/37_ko_nu.md\">\n"
    "<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n- नु → **नु᳓** (*RV*-1)\n</details>\n</div>\n",
    encoding="utf-8",
  )
  st_data = review.scan_directory(str(st_vp.parent.parent))
  st_item = next(it for it in st_data["items"] if it.vp_file == str(st_vp))
  st_res = review.substitute_canonical_rk_for_item(st_item, hugo_base_dir=str(tmp_path), sync_prefills=True)
  assert 'includetitle="false"' in st_res["post_txt"] and ' title="' not in st_res["post_txt"]
  assert "को᳓ नु᳓ मर्या अ᳓मिथितः" in st_vp.read_text(encoding="utf-8")


def test_composite_multi_cluster_js_include_preserves_target_blocks_and_prefill_sync(tmp_path: Path):
  from pada_svara import review

  site = tmp_path / "vedAH_yajuH"
  content_sub = site / "content" / "taittirIyam" / "sarva-prastutiH" / "05"
  content_sub.mkdir(parents=True)
  static_sp = site / "static" / "taittirIyam" / "sarva-prastutiH"
  static_sp.mkdir(parents=True)

  target_body = (
    "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n"
    "सह᳓ नाव् अवतु ।\n"
    "</details>\n\n"
    "<details><summary>सर्वाष् टीकाः</summary>\n\n"
    "<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n"
    "- सह᳓ (*TS*-97)\n"
    "- अवतु (तिङन्तम्)\n"
    "</details>\n"
    "</details>\n\n"
    "<details open><summary>विश्वास-प्रस्तुतिः (1/2 व्यत्यस्त-स्वराः)</summary>\n\n"
    "[[ओं|ओं᳓]] [[शा᳓न्तिः|शान्तिः]] ।।\n"
    "</details>\n\n"
    "<details><summary>सर्वाष् टीकाः</summary>\n\n"
    "<details><summary>पद-पाठः (यान्त्रिकः - 1/2 व्यत्यस्त-स्वराः)</summary>\n\n"
    "- ओ᳓म् (*TK*-1)\n"
    "- शा᳓न्तिः → **शान्तिः** (पा॰ ८.१.३)\n"
    "</details>\n"
    "</details>\n"
  )
  target_fp = content_sub / "23_sahanAvavatu.md"
  target_fp.write_text("+++\ntitle = \"23\"\n+++\n" + target_body, encoding="utf-8")

  # Host file sorts BEFORE 23_sahanAvavatu.md ('-' < '_') and contains prefilled target_body PLUS its own inline cluster
  host_fp = content_sub / "23-32_Ananda.md"
  host_fp.write_text(
    "+++\ntitle = \"23-32\"\n+++\n"
    "<div class=\"js_include\" includetitle=\"true\" newlevelforh1=\"3\" unfilled url=\"../23_sahanAvavatu/\">\n\n"
    "<details open><summary><h3>23 …{Loading}…</h3></summary>\n"
    + target_body
    + "</details>\n</div>\n\n"
    "<details open><summary>विश्वास-प्रस्तुतिः (1/1 व्यत्यस्त-स्वराः)</summary>\n\n"
    "न᳓ [[प्र᳓त्याचक्षीत|प्रत्या᳓चक्षीत]] ।\n"
    "</details>\n\n"
    "<details><summary>सर्वाष् टीकाः</summary>\n\n"
    "<details><summary>पद-पाठः (यान्त्रिकः - 1/1 व्यत्यस्त-स्वराः)</summary>\n\n"
    "- न᳓ (*TS*-1)\n"
    "- प्र᳓ति → **प्रति** (पा॰ ८.१.७०)\n"
    "</details>\n"
    "</details>\n",
    encoding="utf-8",
  )

  # Unfilled static sarva-prastutiH file outside content scan_dir included from content
  ext_fp = static_sp / "shanno.md"
  ext_fp.write_text(
    "+++\ntitle = \"shanno\"\n+++\n"
    "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n"
    "श᳓न् नो [[मि᳓त्रः|मित्रः᳓]] ।\n"
    "</details>\n\n"
    "<details><summary>सर्वाष् टीकाः</summary>\n\n"
    "<details><summary>पद-पाठः (यान्त्रिकः)</summary>\n\n"
    "- श᳓म् (*TS*-1)\n"
    "- नौ (*TS*-1)\n"
    "- मि᳓त्रः → **मित्रः᳓** (*TS*-2)\n"
    "</details>\n"
    "</details>\n",
    encoding="utf-8",
  )
  unfilled_host = content_sub / "01_shanno_host.md"
  unfilled_host.write_text(
    "+++\ntitle = \"01\"\n+++\n"
    "<div class=\"js_include\" includetitle=\"false\" newlevelforh1=\"2\" unfilled url=\"/vedAH_yajuH/taittirIyam/sarva-prastutiH/shanno.md\"></div>\n",
    encoding="utf-8",
  )

  data = review.scan_directory(str(content_sub))
  items = data["items"]
  assert len(items) == 4  # 1 (shanno) + 1 (host inline) + 2 (23_sahanAvavatu)

  saha_items = [it for it in items if it.vp_file == str(target_fp)]
  assert len(saha_items) == 2
  for si in saha_items:
    assert si.display_file == str(target_fp)
    assert si.pp_file == str(target_fp)
    assert si.kind == "both"
    assert si.pp_block_idx == 1
    assert si.pp_lines == ["- ओ᳓म् (*TK*-1)", "- शा᳓न्तिः → **शान्तिः** (पा॰ ८.१.३)"]
    assert si.host_files == [str(host_fp)]
  assert saha_items[0].pp_target_idx == 0 and "ओ᳓म्" in saha_items[0].pp_line_core
  assert saha_items[1].pp_target_idx == 1 and "शान्तिः" in saha_items[1].pp_line_core

  ext_items = [it for it in items if it.vp_file == str(ext_fp)]
  assert len(ext_items) == 1
  assert ext_items[0].kind == "both"
  assert ext_items[0].pp_file == str(ext_fp)
  assert str(unfilled_host) in ext_items[0].host_files

  host_items = [it for it in items if it.vp_file == str(host_fp)]
  assert len(host_items) == 1
  assert host_items[0].pp_block_idx == 0

  # Editing 23_sahanAvavatu refreshes its prefill inside 23-32_Ananda.md
  res_sub = review.apply_vp_decision_for_item(
    saha_items[0],
    "accept",
    sibling_items=saha_items,
    sync_prefills=True,
    hugo_base_dir=str(tmp_path),
    scan_dir=str(content_sub),
  )
  assert str(host_fp) in res_sub["refreshed_hosts"]
  assert "ओं᳓ [[शा᳓न्तिः|शान्तिः]]" in host_fp.read_text(encoding="utf-8")

  # Feedback on host inline cluster targets host's own PP block after </div>, NOT prefilled target_body inside js_include
  review.insert_feedback_for_item(
    host_items[0],
    "Check pratya",
    sync_prefills=False,
    hugo_base_dir=str(tmp_path),
  )
  host_after = host_fp.read_text(encoding="utf-8")
  pre, post = host_after.split("</div>", 1)
  assert "Check pratya" not in pre and "- प्र᳓ति → **प्रति** (पा॰ ८.१.७०) +++(Check pratya!!)+++" in post



