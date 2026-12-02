"""Tests for edit-core-comm scanner, surgical block saver, FastAPI routes, and local-diff-san launcher."""

from __future__ import annotations

import http.server
import json
import os
import shutil
import subprocess
import threading
from pathlib import Path

import pytest
from edit_core_comm import core, server
from fastapi.testclient import TestClient


def _git_init_and_commit(repo_dir: Path) -> None:
  subprocess.run(["git", "init"], cwd=repo_dir, check=True, capture_output=True)
  subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo_dir, check=True, capture_output=True)
  subprocess.run(["git", "config", "user.name", "Test"], cwd=repo_dir, check=True, capture_output=True)
  subprocess.run(["git", "add", "."], cwd=repo_dir, check=True, capture_output=True)
  subprocess.run(["git", "commit", "-m", "initial"], cwd=repo_dir, check=True, capture_output=True)


def test_inline_sarva_prastuti_scan_and_surgical_save(tmp_path: Path):
  repo = tmp_path / "vedAH_yajuH"
  folder = repo / "content" / "vaikhAnasaH" / "sarva-prastutiH" / "07"
  folder.mkdir(parents=True)

  f1 = folder / "01.md"
  f1.write_text(
    "+++\ntitle = \"०१\"\n+++\n\n"
    "## 1.1 विष्णु\n\n"
    "<details open><summary>विश्वास-प्रस्तुतिः - ०१ (4/13 व्यत्यस्त-स्वराः)</summary>\n\n"
    "ॐ वि᳓ष्णुः  \nपरमः᳓ पुराणः᳓ ॥\n"
    "</details>\n\n"
    "<details><summary>सर्वाष् टीकाः</summary>\n\n"
    "<details><summary>मूलम्</summary>\n\nॐ विष्णुः परमः ॥\n</details>\n\n"
    "<details><summary>मूलम् - १९४५ (भास्करीयम्)</summary>\n\nविष्णुस्सर्वेषाम् ॥\n</details>\n\n"
    "<details><summary>पद-पाठः (यान्त्रिकः - 4/13 व्यत्यस्त-स्वराः)</summary>\n\n- वि᳓ष्णुः\n</details>\n\n"
    "<details><summary>श्रीनिवास-यज्वा</summary>\n\nव्याप्नोतीति विष्णुः  \nसर्वव्यापकः [[??]] ॥\n</details>\n"
    "</details>\n\n"
    "## 1.2 पुरुषः\n\n"
    "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n"
    "पु᳓रुषः शा᳓श्वतः ॥\n"
    "</details>\n\n"
    "<details><summary>सर्वाष् टीकाः</summary>\n\n"
    "<details><summary>मूलम्</summary>\n\nपुरुषः शाश्वतः ॥\n</details>\n"
    "</details>\n",
    encoding="utf-8",
  )
  _git_init_and_commit(repo)

  data = core.scan_target(str(folder))
  assert len(data["units"]) == 2
  assert data["default_commentaries"] == ["श्रीनिवास-यज्वा"]
  cat_roles = {c["key"]: c["role"] for c in data["catalog"]}
  assert cat_roles["श्रीनिवास-यज्वा"] == "commentary"
  assert cat_roles["मूलम्"] == "mula"
  assert cat_roles["मूलम् - १९४५ (भास्करीयम्)"] == "mula"
  assert cat_roles["पद-पाठः (यान्त्रिकः)"] == "padapatha"

  app = server.create_app(initial_target=str(folder))
  client = TestClient(app)

  # Default filter picks श्रीनिवास-यज्वा and hides मूलम्/पद-पाठः
  ws = client.get("/api/workspace").json()
  assert ws["selected_commentaries"] == ["श्रीनिवास-यज्वा"]
  assert len(ws["units"]) == 2
  assert [b["block_title"] for b in ws["units"][0]["selected_blocks"]] == ["श्रीनिवास-यज्वा"]
  assert ws["units"][1]["selected_blocks"] == []

  # Filter with only_with_comm hides second unit lacking श्रीनिवास-यज्वा
  ws_comm = client.get("/api/workspace", params={"only_with_comm": "true"}).json()
  assert len(ws_comm["units"]) == 1

  # Save edits to VP (preserving trailing two-space hard break!) and श्रीनिवास-यज्वा
  vp_blk = ws["units"][0]["vp_block"]
  comm_blk = ws["units"][0]["selected_blocks"][0]
  res_vp = client.post(
    "/api/save_block",
    json={"block_id": vp_blk["block_id"], "body": "ॐ वि᳓ष्णुः  \nपरमः᳓ पुराणः᳓ स᳓दा ॥"},
  )
  assert res_vp.status_code == 200, res_vp.text
  assert res_vp.json()["saved"] is True

  res_c = client.post(
    "/api/save_block",
    json={"block_id": comm_blk["block_id"], "body": "व्याप्नोतीति विष्णुः  \nसर्वव्यापकः सर्वेश्वरः ॥"},
  )
  assert res_c.status_code == 200, res_c.text
  assert res_c.json()["saved"] is True

  after_txt = f1.read_text(encoding="utf-8")
  assert "ॐ वि᳓ष्णुः  \nपरमः᳓ पुराणः᳓ स᳓दा ॥" in after_txt
  assert "सर्वव्यापकः सर्वेश्वरः ॥" in after_txt
  # Unrelated मूलम्, पद-पाठः, and second unit stay intact verbatim
  assert "विष्णुस्सर्वेषाम् ॥" in after_txt
  assert "- वि᳓ष्णुः" in after_txt
  assert "पु᳓रुषः शा᳓श्वतः ॥" in after_txt

  # External conflict (409) and unbalanced tags (400) protections
  bad_bal = client.post(
    "/api/save_block",
    json={"block_id": comm_blk["block_id"], "body": "<details><summary>broken</summary>unclosed"},
  )
  assert bad_bal.status_code == 400

  f1.write_text(after_txt.replace("सर्वेश्वरः", "ईश्वरः"), encoding="utf-8")
  conflict = client.post(
    "/api/save_block",
    json={"block_id": comm_blk["block_id"], "body": "another edit"},
  )
  assert conflict.status_code == 409

  # Affected files sidebar reflects edited git-dirty file with local-diff-san link
  ws_after = client.get("/api/workspace").json()
  aff_paths = [a["file_path"] for a in ws_after["affected_files"]]
  assert str(f1) in aff_paths
  assert ws_after["affected_files"][0]["local_diff_url"].startswith("/api/open_local_diff?path=")


def test_included_static_blocks_prefill_sync_and_local_diff_links(tmp_path: Path):
  repo = tmp_path / "mahAbhAratam"
  host_dir = repo / "content" / "vyAsaH" / "shlokashaH" / "gItA" / "sarva-prastutiH" / "01"
  host_dir.mkdir(parents=True)

  static_base = repo / "static" / "vyAsaH" / "shlokashaH" / "gItA"
  vp_f = static_base / "saMskRtam" / "vishvAsa-prastutiH" / "01" / "02_dRShTvA.md"
  mula_f = static_base / "saMskRtam" / "mUlam" / "01" / "02_dRShTvA.md"
  shankara_f = static_base / "saMskRtam" / "shankaraH" / "sarvASh_TIkAH" / "01" / "02_dRShTvA.md"
  ramanuja_f = static_base / "saMskRtam" / "rAmAnujaH" / "sarvASh_TIkAH" / "01" / "02_dRShTvA.md"
  eng_f = static_base / "english" / "sarvASh_TIkAH" / "01" / "02_dRShTvA.md"
  sridhara_f = static_base / "saMskRtam" / "shrIdhara-svAmI" / "01" / "02_dRShTvA.md"
  for p in (vp_f, mula_f, shankara_f, ramanuja_f, eng_f, sridhara_f):
    p.parent.mkdir(parents=True, exist_ok=True)

  vp_f.write_text('+++\ntitle = "02"\n+++\n\nदृष्ट्वा तु पाण्डवानीकम् ॥1.2॥\n', encoding="utf-8")
  mula_f.write_text('+++\ntitle = "02"\n+++\n\n<details><summary>मूलम् - प्रसिद्धम्</summary>\n\nदृष्ट्वा तु ॥\n</details>\n', encoding="utf-8")
  shankara_f.write_text(
    '+++\ntitle = "02"\n+++\n\n'
    '<details><summary>शङ्करः - मूलम्</summary>\n\nNa vyAkhyAtam.\n</details>\n\n'
    '<details><summary>रामरायः - २</summary>\n\nरामरायटीका आद्या।\n</details>\n\n'
    '<details><summary>गम्भीरानन्दः</summary>\n\nGambhirananda note.\n</details>\n',
    encoding="utf-8",
  )
  ramanuja_f.write_text(
    '+++\ntitle = "02"\n+++\n\n<details><summary>आदिदेवानन्दः</summary>\n\nRamanuja-Adidevananda.\n</details>\n',
    encoding="utf-8",
  )
  eng_f.write_text(
    '+++\ntitle = "02"\n+++\n\n<details><summary>आदिदेवानन्दः</summary>\n\nEnglish-Adidevananda.\n</details>\n',
    encoding="utf-8",
  )
  sridhara_f.write_text('+++\ntitle = "02"\n+++\n\nश्रीधरव्याख्या ॥\n', encoding="utf-8")

  host_f = host_dir / "02_dRShTvA.md"
  host_f.write_text(
    '+++\ntitle = "02 दृष्ट्वा तु"\n+++\n'
    '<div class="js_include" newlevelforh1="2" title="विश्वास-प्रस्तुतिः" unfilled url="/mahAbhAratam/vyAsaH/shlokashaH/gItA/saMskRtam/vishvAsa-prastutiH/01/02_dRShTvA.md">\n\n'
    '<details open><summary><h2>विश्वास-प्रस्तुतिः …{Loading}…</h2></summary>\n\nदृष्ट्वा तु पाण्डवानीकम् ॥1.2॥\n</details>\n\n</div>\n\n'
    '<div class="js_include collapsed" newlevelforh1="2" title="मूलम्" unfilled url="/mahAbhAratam/vyAsaH/shlokashaH/gItA/saMskRtam/mUlam/01/02_dRShTvA.md">\n\n'
    '<details><summary><h2>मूलम् …{Loading}…</h2></summary>\n<details><summary>मूलम् - प्रसिद्धम्</summary>\n\nदृष्ट्वा तु ॥\n</details>\n</details>\n\n</div>\n\n'
    '<div class="js_include" newlevelforh1="2" title="रामानुजः" unfilled url="/mahAbhAratam/vyAsaH/shlokashaH/gItA/saMskRtam/rAmAnujaH/sarvASh_TIkAH/01/02_dRShTvA.md">\n\n'
    '<details open><summary><h2>रामानुजः …{Loading}…</h2></summary>\n<details><summary>आदिदेवानन्दः</summary>\n\nRamanuja-Adidevananda.\n</details>\n</details>\n\n</div>\n\n'
    '<div class="js_include" newlevelforh1="2" title="शङ्करः" unfilled url="/mahAbhAratam/vyAsaH/shlokashaH/gItA/saMskRtam/shankaraH/sarvASh_TIkAH/01/02_dRShTvA.md">\n\n'
    '<details open><summary><h2>शङ्करः …{Loading}…</h2></summary>\n'
    '<details><summary>शङ्करः - मूलम्</summary>\n\nNa vyAkhyAtam.\n</details>\n\n'
    '<details><summary>रामरायः - २</summary>\n\nरामरायटीका आद्या।\n</details>\n\n'
    '<details><summary>गम्भीरानन्दः</summary>\n\nGambhirananda note.\n</details>\n'
    '</details>\n\n</div>\n\n'
    '<div class="js_include" newlevelforh1="2" title="श्रीधर-स्वामी" unfilled url="/mahAbhAratam/vyAsaH/shlokashaH/gItA/saMskRtam/shrIdhara-svAmI/01/02_dRShTvA.md">\n\n'
    '<details open><summary><h2>श्रीधर-स्वामी …{Loading}…</h2></summary>\n\nश्रीधरव्याख्या ॥\n</details>\n\n</div>\n\n'
    '<div class="js_include" newlevelforh1="2" title="English" unfilled url="/mahAbhAratam/vyAsaH/shlokashaH/gItA/english/sarvASh_TIkAH/01/02_dRShTvA.md">\n\n'
    '<details open><summary><h2>English …{Loading}…</h2></summary>\n<details><summary>आदिदेवानन्दः</summary>\n\nEnglish-Adidevananda.\n</details>\n</details>\n\n</div>\n',
    encoding="utf-8",
  )
  _git_init_and_commit(repo)

  launched_calls: list[tuple[list[str], bool]] = []

  def _fake_launcher(paths, *, open_browser=False, **_kw):
    launched_calls.append((list(paths), open_browser))
    return "http://127.0.0.1:8772/"

  # Point directly to single file host_f
  app = server.create_app(
    initial_target=str(host_f),
    local_diff_launcher=_fake_launcher,
  )
  client = TestClient(app)

  ws = client.get(
    "/api/workspace",
    params=[("comm", "शङ्करः › रामरायः"), ("comm", "English › आदिदेवानन्दः"), ("comm", "श्रीधर-स्वामी")],
  ).json()
  assert len(ws["units"]) == 1
  u = ws["units"][0]
  assert u["vp_block"]["source_file"] == os.path.normpath(vp_f)
  assert [b["filter_key"] for b in u["selected_blocks"]] == [
    "शङ्करः › रामरायः",
    "श्रीधर-स्वामी",
    "English › आदिदेवानन्दः",
  ]
  # Distinct Adi-devananda keys under Ramanuja vs English + शङ्करः - मूलम् treated as commentary (not mula)
  cat_map = {c["key"]: c["role"] for c in ws["catalog"]}
  assert cat_map["रामानुजः › आदिदेवानन्दः"] == "commentary"
  assert cat_map["English › आदिदेवानन्दः"] == "commentary"
  assert cat_map["शङ्करः › शङ्करः - मूलम्"] == "commentary"
  assert cat_map["मूलम् - प्रसिद्धम्"] == "mula"

  # Batch save VP (bare static) + Ramaraya (static_details) + Sridhara (bare static) -> syncs host_f!
  ramaraya_blk = u["selected_blocks"][0]
  sridhara_blk = u["selected_blocks"][1]
  batch_resp = client.post(
    "/api/save_blocks",
    json={
      "edits": [
        {"block_id": u["vp_block"]["block_id"], "body": "**दृष्ट्वा** तु पाण्डवानीकम् ॥1.2॥"},
        {"block_id": ramaraya_blk["block_id"], "body": "रामरायटीका परिष्कृता।"},
        {"block_id": sridhara_blk["block_id"], "body": "श्रीधरव्याख्या संशुद्धा ॥"},
      ],
      "sync_prefills": True,
    },
  )
  assert batch_resp.status_code == 200, batch_resp.text
  b_data = batch_resp.json()
  affected = set(b_data["affected_files"])
  assert {str(vp_f), str(shankara_f), str(sridhara_f), str(host_f)}.issubset(affected)

  # Check authoritative files on disk preserved frontmatter and siblings
  assert "**दृष्ट्वा** तु पाण्डवानीकम् ॥1.2॥" in vp_f.read_text(encoding="utf-8")
  sh_txt = shankara_f.read_text(encoding="utf-8")
  assert "रामरायटीका परिष्कृता।" in sh_txt and "Gambhirananda note." in sh_txt
  assert "श्रीधरव्याख्या संशुद्धा ॥" in sridhara_f.read_text(encoding="utf-8")

  # Check host prefill sync updated host_f cleanly with balanced tags
  host_after = host_f.read_text(encoding="utf-8")
  assert "**दृष्ट्वा** तु पाण्डवानीकम् ॥1.2॥" in host_after
  assert "रामरायटीका परिष्कृता।" in host_after
  assert "श्रीधरव्याख्या संशुद्धा ॥" in host_after

  # Verify local-diff-san redirect link & JSON launcher receive affected files
  redir = client.get("/api/open_local_diff", params={"scope": "all"}, follow_redirects=False)
  assert redir.status_code == 302
  assert redir.headers["location"] == "http://127.0.0.1:8772/"
  assert len(launched_calls) == 1 and str(host_f) in launched_calls[0][0] and str(vp_f) in launched_calls[0][0]

  launch_json = client.post("/api/launch_local_diff", json={"scope": "session", "open_browser": True})
  assert launch_json.status_code == 200
  assert launch_json.json()["url"] == "http://127.0.0.1:8772/"


def test_ensure_local_diff_running_reuse_and_spawn(monkeypatch: pytest.MonkeyPatch, tmp_path: Path):
  captured_posts: list[dict] = []

  class _MockLDHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
      if self.path == "/api/meta":
        body = json.dumps({"app": "local-diff-san", "has_active_ui": True}).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        return
      self.send_response(404)
      self.end_headers()

    def do_POST(self):
      if self.path == "/api/compare":
        ln = int(self.headers.get("Content-Length") or "0")
        captured_posts.append(json.loads(self.rfile.read(ln).decode("utf-8")))
        body = json.dumps({"items": []}).encode("utf-8")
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

  httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _MockLDHandler)
  th = threading.Thread(target=httpd.serve_forever, daemon=True)
  th.start()
  try:
    f1 = tmp_path / "a.md"
    f2 = tmp_path / "b.md"
    f1.write_text("a", encoding="utf-8")
    f2.write_text("b", encoding="utf-8")
    with monkeypatch.context() as mp:
      mp.setenv("DIFF_SAN_SERVER_REGISTRY_DIR", str(tmp_path / "reg_ld"))
      url = server.ensure_local_diff_running([str(f1), str(f2)], default_port=httpd.server_address[1])
      assert url == f"http://127.0.0.1:{httpd.server_address[1]}/"
      assert captured_posts and captured_posts[0]["mode"] == "git_head"
      assert captured_posts[0]["paths"] == [os.path.normpath(f1), os.path.normpath(f2)]

      # Test spawn fallback passes --head when no server is running
      spawned: list[list[str]] = []
      probe_calls = {"n": 0}

      def _fake_probe(app_name, *, default_port, meta_path="/api/meta", timeout=0.8):
        probe_calls["n"] += 1
        return None if probe_calls["n"] == 1 else {"url": f"http://127.0.0.1:{default_port}/", "meta": {"app": "local-diff-san"}}

      mp.setattr(server.local_helpers, "probe_running_server", _fake_probe)
      url2 = server.ensure_local_diff_running(
        [str(f1), str(f2)],
        default_port=18772,
        popen_fn=lambda cmd, **_kw: spawned.append(list(cmd)),
      )
      assert url2 == "http://127.0.0.1:18772/"
      assert spawned and "--head" in spawned[0] and str(f1) in spawned[0] and str(f2) in spawned[0]
  finally:
    httpd.shutdown()
    httpd.server_close()


def test_composite_whole_file_include_saves_target_and_syncs_host(tmp_path: Path):
  repo = tmp_path / "vedAH_yajuH"
  folder = repo / "content" / "taittirIyam" / "sarva-prastutiH" / "05"
  folder.mkdir(parents=True)

  body_23 = (
    "<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\n"
    "सह᳓ नाव् अवतु ।\n"
    "</details>\n\n"
    "<details><summary>सर्वाष् टीकाः</summary>\n\n"
    "<details><summary>भट्टभास्कर-टीका</summary>\n\nनौ त्वां मां च अवतु ।\n</details>\n"
    "</details>\n"
  )
  target_fp = folder / "23_sahanAvavatu.md"
  target_fp.write_text('+++\ntitle = "२३ सहनाववतु"\n+++\n' + body_23, encoding="utf-8")

  host_fp = folder / "23-32_Ananda.md"
  host_fp.write_text(
    '+++\ntitle = "२३-३२"\n+++\n'
    '<div class="js_include" includetitle="true" newlevelforh1="3" unfilled url="../23_sahanAvavatu/">\n\n'
    '<details open><summary><h3>२३ …{Loading}…</h3></summary>\n' + body_23 + '</details>\n</div>\n\n'
    '<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\nब्रह्म-विद् आप्नोति ।\n</details>\n\n'
    '<details><summary>सर्वाष् टीकाः</summary>\n\n'
    '<details><summary>भट्टभास्कर-टीका</summary>\n\nइयम् आनन्दवल्ली ।\n</details>\n'
    '</details>\n',
    encoding="utf-8",
  )
  _git_init_and_commit(repo)

  client = TestClient(server.create_app(initial_target=str(folder)))
  ws = client.get("/api/workspace").json()
  # Exactly 2 unique units (no duplicate extraction from host_fp's prefill of 23_sahanAvavatu)
  assert len(ws["units"]) == 2
  saha_u = next(u for u in ws["units"] if u["vp_block"]["source_file"] == str(target_fp))
  host_u = next(u for u in ws["units"] if u["vp_block"]["source_file"] == str(host_fp))

  # Save commentary edit on saha_u -> updates 23_sahanAvavatu.md and syncs 23-32_Ananda.md prefill
  saha_c = saha_u["selected_blocks"][0]
  res = client.post(
    "/api/save_block",
    json={"block_id": saha_c["block_id"], "body": "नौ त्वां मां च रक्षतु ।"},
  )
  assert res.status_code == 200 and res.json()["saved"] is True
  assert str(host_fp) in res.json()["refreshed_hosts"]
  assert "नौ त्वां मां च रक्षतु ।" in target_fp.read_text(encoding="utf-8")
  assert "नौ त्वां मां च रक्षतु ।" in host_fp.read_text(encoding="utf-8")

  # Host's own inline block saves cleanly after </div> without touching the prefill
  host_c = host_u["selected_blocks"][0]
  res2 = client.post(
    "/api/save_block",
    json={"block_id": host_c["block_id"], "body": "इयम् आनन्दवल्ली ब्रह्मप्राप्तिफला ।"},
  )
  assert res2.status_code == 200 and res2.json()["saved"] is True
  assert "इयम् आनन्दवल्ली ब्रह्मप्राप्तिफला ।" in host_fp.read_text(encoding="utf-8").split("</div>", 1)[1]


def test_cli_main_suggest_and_html_js_syntax(monkeypatch: pytest.MonkeyPatch, tmp_path: Path):
  root = tmp_path / "vishvAsa"
  cdir = root / "mahAbhAratam" / "content" / "gItA"
  cdir.mkdir(parents=True)
  sample_md = cdir / "01.md"
  sample_md.write_text(
    "+++\ntitle = \"01\"\n+++\n<details open><summary>विश्वास-प्रस्तुतिः</summary>\n\nधर्मक्षेत्रे\n</details>\n",
    encoding="utf-8",
  )

  sugs = server.suggest_targets(str(cdir), vishvasa_root=root)
  assert str(sample_md) in sugs

  with monkeypatch.context() as mp:
    mp.setenv("DIFF_SAN_SERVER_REGISTRY_DIR", str(tmp_path / "reg_ecc"))
    mp.setattr(server.local_helpers, "probe_running_server", lambda *a, **kw: None)
    calls: list[str] = []
    mp.setattr(server.local_helpers, "kill_other_server_instances", lambda **kw: calls.append("kill") or [])
    mp.setattr(server.local_helpers, "find_free_port", lambda p: calls.append("port") or p)
    mp.setattr(server.uvicorn, "run", lambda *a, **kw: calls.append("run"))
    assert server.main([str(sample_md), "-c", "शङ्करः", "--no-browser", "--port", "18774"]) == 0
    assert calls == ["kill", "port", "run"]

  html = server.load_html_template()
  assert "edit-core-comm" in html and "/api/open_local_diff" in html and "</textarea>" in html

  node_bin = shutil.which("node")
  if node_bin:
    script_start = html.rindex("<script>") + len("<script>")
    script_end = html.rindex("</script>")
    js_code = html[script_start:script_end]
    # Run lightweight Node harness verifying syntax, rendering with local-diff-san links, and save flow
    harness = (
      "const elems = {};\n"
      "function makeEl(id) { return elems[id] || (elems[id] = { id, value: '', innerHTML: '', textContent: '', checked: false, style: {}, className: '', disabled: false, classList: { _s: new Set(), add(c){this._s.add(c);}, remove(c){this._s.delete(c);}, toggle(c,on){on===undefined?(this._s.has(c)?this._s.delete(c):this._s.add(c)):(on?this._s.add(c):this._s.delete(c));}, contains(c){return this._s.has(c);} }, addEventListener(){}, querySelectorAll(){ return []; }, querySelector(){ return null; }, focus(){}, scrollIntoView(){} }); }\n"
      "globalThis.document = { documentElement: { style: { setProperty(){} } }, getElementById: id => makeEl(id), querySelectorAll: () => [], querySelector: () => null, addEventListener(){}, activeElement: null };\n"
      "globalThis.window = { addEventListener(){} };\n"
      "globalThis.CSS = { escape: s => s };\n"
      "globalThis.localStorage = { _d: {}, getItem(k){return this._d[k] ?? null;}, setItem(k,v){this._d[k]=v;}, removeItem(k){delete this._d[k];} };\n"
      "globalThis.getComputedStyle = () => ({ getPropertyValue: () => '23px' });\n"
      "const fetchCalls = [];\n"
      "const sampleWs = {\n"
      "  target_path: '/tmp/01.md', total_units: 1, filtered_total: 1, page: 1, total_pages: 1,\n"
      "  catalog: [{ key: 'शङ्करः › आनन्दगिरिः', role: 'commentary', unit_count: 1 }],\n"
      "  selected_commentaries: ['शङ्करः › आनन्दगिरिः'],\n"
      "  file_summaries: [{ file_path: '/tmp/01.md', rel_path: 'r/01.md', file_title: '01', unit_count: 1, dirty_units: 1, git_xy: ' M' }],\n"
      "  affected_files: [{ file_path: '/tmp/s.md', rel_path: 'r/s.md', git_xy: ' M', edited_in_session: true, synced_in_session: false, local_diff_url: '/api/open_local_diff?path=%2Ftmp%2Fs.md' }],\n"
      "  all_affected_local_diff_url: '/api/open_local_diff?scope=all',\n"
      "  units: [{\n"
      "    unit_id: 'u1', display_file: '/tmp/01.md', display_rel: 'r/01.md', file_title: '01', section_heading: '## 1.1', unit_idx: 0,\n"
      "    vp_block: { block_id: 'vp1', filter_key: 'विश्वास-प्रस्तुतिः', block_title: 'विश्वास-प्रस्तुतिः', source_file: '/tmp/vp.md', source_rel: 'r/vp.md', source_git_xy: ' M', body: 'धर्मक्षेत्रे', orig_sha1: 'a', host_files: ['/tmp/01.md'] },\n"
      "    selected_blocks: [{ block_id: 'c1', filter_key: 'शङ्करः › आनन्दगिरिः', block_title: 'आनन्दगिरिः', source_file: '/tmp/s.md', source_rel: 'r/s.md', source_git_xy: ' M', body: 'टीका', orig_sha1: 'b', host_files: ['/tmp/01.md'] }],\n"
      "  }],\n"
      "};\n"
      "globalThis.fetch = async (url, opts) => {\n"
      "  fetchCalls.push({ url, opts });\n"
      "  if (url === '/api/meta') return { ok: true, json: async () => ({ target_path: '/tmp/01.md', has_comm_override: false, selected_commentaries: ['शङ्करः › आनन्दगिरिः'] }) };\n"
      "  if (url.startsWith('/api/workspace')) return { ok: true, json: async () => sampleWs };\n"
      "  if (url === '/api/save_block') return { ok: true, json: async () => ({ ok: true, saved: true, source_file: '/tmp/vp.md', affected_files: ['/tmp/vp.md'], local_diff_url: '/api/open_local_diff?path=%2Ftmp%2Fvp.md', orig_sha1: 'x', body: 'new' }) };\n"
      "  return { ok: true, json: async () => ({}) };\n"
      "};\n"
      + js_code.replace("\nbootstrap();\n", "\n")
      + "\n(async () => {\n"
      + "  await bootstrap();\n"
      + "  if (!elems.unitsContainer.innerHTML.includes('/api/open_local_diff?path=')) throw new Error('Missing unit local-diff-san link');\n"
      + "  if (!elems.affectedList.innerHTML.includes('local-diff-san ↗')) throw new Error('Missing affected local-diff-san link');\n"
      + "  dirtyDrafts['vp1'] = 'edited vp';\n"
      + "  await saveOneBlock('vp1');\n"
      + "  if (!fetchCalls.some(c => c.url === '/api/save_block')) throw new Error('saveOneBlock did not POST /api/save_block');\n"
      + "  console.log('UI_HARNESS_OK');\n"
      + "})().catch(e => { console.error(e); process.exit(1); });\n"
    )
    js_path = tmp_path / "harness.mjs"
    js_path.write_text(harness, encoding="utf-8")
    proc = subprocess.run([node_bin, str(js_path)], capture_output=True, text=True, check=False)
    assert proc.returncode == 0 and "UI_HARNESS_OK" in proc.stdout, proc.stderr + proc.stdout
