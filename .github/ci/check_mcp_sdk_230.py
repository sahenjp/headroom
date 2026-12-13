"""CI-only validator: permit just the expected matrix and fixed diagnostics."""
import json, re, sys
def verify(ok):
    if not ok:
        raise ValueError()
def clean():
    out = sys.stdin.buffer.read(8193)
    verify(len(out) <= 8192)
    data = json.loads(out)
    if type(data) is dict and data.get("status") == "setup_error":
        reasons = {
            "setup": {"platform","loopback","runtime_pin"},
            "packages": {"lock","inventory","versions","records","sdk_import","module_origin",
                         "missing_module","import_error","missing_file","permission",
                         "key_error","value_error","os_error"},
        }
        verify(set(data) == {"status","phase","category"})
        phase, category = data["phase"], data["category"]
        verify(phase in reasons and category in reasons[phase])
        verify(out == (json.dumps(data,sort_keys=True,separators=(",",":")) + "\n").encode("ascii"))
        print("SDK fixture setup_error:",phase,category)
        return 2
    verify(set(data) == {"sdk","binary","records","synthetic","rows"})
    verify(data["sdk"] == "2.3.0" and data["synthetic"] is True)
    verify(data["binary"] == "db0dfa36b8f424325e35dc4b35a5056c044654f9a681ac6a31b2330c53c0ce10")
    records = data["records"]
    verify(set(records) == {"mcp","mcp-types"} and all(re.fullmatch(r"[0-9a-f]{64}",v) for v in records.values()))
    rows = data["rows"]
    combos = [(t,m,s) for t in ("stdio","http") for m in ("auto","legacy") for s in (True,False)]
    verify(type(rows) is list and len(rows) == len(combos))
    labels = []
    ok = True
    allowed = {"setup_peer","connect","negotiation","registry","known_proxy","synthetic_store",
               "known_local","close","peer_counts"}
    for c, r in zip(combos, rows, strict=True):
        t, m, s = c
        expected = dict(transport=t,mode=m,stats=s,status="pass",version="2024-11-05",tools=3 if s else 2,
                        local_retrieval=1,peer_gets=2 if t=="stdio" else 0)
        label = "pass"
        if r.get("status") == "error":
            verify(r.get("phase") in allowed)
            label = r["phase"]
            expected = dict(transport=t,mode=m,stats=s,status="error",phase=label)
            ok = False
        verify(json.dumps(r,sort_keys=True) == json.dumps(expected,sort_keys=True))
        labels.append([t,m,s,label])
    print(json.dumps({"sdk":"2.3.0","records":records,"matrix":labels,"pass":ok},sort_keys=True))
    return 0 if ok else 1
try:
    sys.exit(clean())
except Exception:
    print("SDK fixture setup or evidence validation failed")
    sys.exit(2)
