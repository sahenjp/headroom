"""Audit the locked workspace before compiling; retain the old pilots separately."""
from hashlib import sha256
from pathlib import Path
from types import ModuleType
import json, re, sys, tomllib

ROOT = Path.cwd()
CI = ROOT/".github/ci"
LOCK = "85fe8ed50e9f6c77f7439e1144a82298ff51e8017c4d3d66d197daf938600251"
PRODUCT = "7c4cc47968be0899e09c9b29914c6e859592b80b"
GIT = "98f9de769fb6313373fcfb70ad97e252a479b9846242831e7003cc46a220d0ce"
HELPER = "5427c3d54e26c7dce8441bb7207a93c1ba408cf284b2f82da2704038e53a128b"
phase = "inputs"

def check(ok):
    if not ok:
        raise ValueError("invalid evidence")

def load(name, pin):
    file = CI/name
    check(file.resolve(strict=True)==file)
    raw = file.read_bytes()
    check(sha256(raw).hexdigest()==pin)
    module = ModuleType(name)
    exec(compile(raw,str(file),"exec"),module.__dict__)
    return module

def project_and_reverse(old, git, raw, rows):
    # Cargo's lock for the prior 46-node co-link pilot is independently pinned.
    # Project only for a byte comparison. Neither projection is used by cargo.
    chunks = raw.decode().split("[[package]]")
    selected = [chunks[0]]
    inverse = [chunks[0]]
    required = {
        "potential_utf": ("serde_core","writeable"),
        "tinystr": ("serde_core",),
        "zerotrie": ("zerovec",),
        "zerovec": ("serde",),
    }
    for block,pkg in zip(chunks[1:],rows,strict=True):
        n,v,s = pkg["name"],pkg["version"],pkg.get("source")
        if s==git.SOURCE or (s==old.REGISTRY and n in old.VENDOR and v==old.VENDOR[n][0]):
            # Only one syn version is selected by the pilot.
            selected.append(block.replace(' "syn 3.0.9",\n',' "syn",\n'))
        if n in required:
            check(s==old.REGISTRY and v==old.VENDOR[n][0])
            for name in required.pop(n):
                line = f' "{name}",\n'
                check(block.count(line)==1 and pkg["dependencies"].count(name)==1)
                block = block.replace(line,"",1)
        inverse.append(block)
    check(not required and len(selected)==46)
    before = "[[package]]".join(inverse)
    check(old.digest(before.encode())=="31c32efac1caee76559c0ae449d41cfc5c6bc10d84ce837e30c4c6fb3a7e2a81")
    selected.insert(2,'\nname = "cjk046-proof"\nversion = "0.0.0"\ndependencies = [\n'
                      ' "icu_segmenter",\n "idna",\n "regex",\n]\n\n')
    projection = "[[package]]".join(selected).removesuffix("\n").encode()
    check(old.digest(projection)==git.GIT_LOCK)
    line = f'source = "{git.SOURCE}"\n'.encode()
    check(projection.count(line)==7 and old.digest(projection.replace(line,b""))==git.PILOT_LOCK)
    print("Five registry edges; projected Git:",git.GIT_LOCK,"path:",git.PILOT_LOCK,flush=True)
    return inverse

def lock_audit(old, git, work):
    raw = old.read(ROOT/"Cargo.lock")
    check(old.digest(raw)==LOCK)
    data = tomllib.loads(raw.decode())
    check(data.keys()=={"version","package"} and data["version"]==4)
    rows = data["package"]
    ids = {(r["name"],r["version"],r.get("source")) for r in rows}
    check(len(ids)==len(rows)==245)
    check({i for i in ids if i[2] not in (None,old.REGISTRY)}==
          {(n,"2.2.0",git.SOURCE) for n in git.TREES})
    check({n for n,v,s in ids if s is None}==
          {"headroom-"+k for k in ("cli","core","store","mcp","proxy")})
    manifest = tomllib.loads(old.read(ROOT/"Cargo.toml").decode())
    check(manifest["patch"]=={git.URL:{n:"="+old.VENDOR[n][0] for n in git.PATCHES}})
    # Reconstruct a separate, byte-identical prior lock, never a fallback for the product.
    blocks = project_and_reverse(old,git,raw,rows)
    previous = "[[package]]".join(b for b in blocks if git.SOURCE not in b)
    check(previous.count(' "icu_segmenter",\n')==1)
    previous = previous.replace(' "icu_segmenter",\n',"")
    previous = re.sub(r'"(icu_collections|icu_locale_core|icu_provider) 2\.4\.0"',r'"\1"',previous)
    check(old.digest(previous.encode())==old.ROOT_LOCK)
    prior = work/"prior"
    old.put(prior/"Cargo.lock",previous.encode())
    for key in [*old.SOURCES,"Cargo.lock","Cargo.toml","tests/fixtures/unicode_d46b3fb761b1.json"]:
        path = old.ADAPTER/key
        old.put(prior/path.relative_to(ROOT),old.read(path))
    for key in ("icu046.rs","icu046.toml","icu046-git/Cargo.toml","verify_icu046.py","verify_icu046_git.py"):
        old.put(prior/".github/ci"/key,old.read(CI/key))
    print("Candidate tree:",PRODUCT,"lock:",LOCK,"separate prior lock:",old.ROOT_LOCK,flush=True)
    return ids,rows

def source_check(old, git, work, env, rows):
    home = work/"cargo-home"
    cache = home/"registry/cache/index.crates.io-1949cf8c6b5b557f"
    for n,pin in old.PATHS.items():
        files,m = old.archive(cache,n,"2.2.0",pin)
        old.path_source(n,files,m)
        for k,content in files.items():
            old.put(work/"icu"/n/k,content)
    bases = git.git_checkout(home,work,env)
    for n,(v,license_id) in old.VENDOR.items():
        row, = [p for p in rows if p["name"]==n and p["version"]==v]
        check(row["source"]==old.REGISTRY)
        files,m = old.archive(cache,n,v,row["checksum"])
        check(m["package"]["license"]==license_id)
        base = bases[n,v] = home/"registry/src"/cache.name/(n+"-"+v)
        check(git.inventory(base)==files.keys()|{".cargo-ok"})
        for key,content in files.items():
            check(old.read(base/key)==content)
    return bases

def metadata(old, git, data, ids, bases):
    packages = {p["id"]:p for p in data["packages"]}
    nodes = {r["id"]:r for r in data["resolve"]["nodes"]}
    check(packages.keys()==nodes.keys() and len(packages)==len(data["packages"])==len(data["resolve"]["nodes"]))
    check(data["workspace_root"]==str(ROOT))
    check(set(data["workspace_members"])=={k for k,p in packages.items() if p["source"] is None})
    check({(p["name"],p["version"],p["source"]) for p in packages.values()}==ids)
    pair = {(p["name"],p["version"]):k for k,p in packages.items()}
    check(len(pair)==len(packages)==245)
    for (n,v),base in bases.items():
        p = packages[pair[n,v]]
        check(Path(p["manifest_path"])==base/"Cargo.toml" and base.resolve(strict=True)==base)
        check(p["license"]==("Unicode-3.0" if p["source"]==git.SOURCE else old.VENDOR[n][1]))
        git.targets(p,base,None)
    def deps(k):
        return set(nodes[k]["dependencies"])
    def closure(seed):
        left,seen = [seed],set()
        while left:
            k = left.pop()
            if k not in seen:
                seen.add(k)
                left.extend(deps(k))
        return seen
    segmenter = pair["icu_segmenter","2.2.0"]
    check(segmenter in deps(pair["headroom-core","0.1.0"]) and nodes[segmenter]["features"]==["compiled_data"])
    check(pair["idna_adapter","1.2.2"] in deps(pair["idna","1.1.0"]))
    check(deps(pair["idna_adapter","1.2.2"])=={pair[n,"2.4.0"] for n in ("icu_normalizer","icu_properties")})
    for seed,names,v in ((segmenter,git.TREES,"2.2.0"),(pair["idna","1.1.0"],old.MODERN,"2.4.0")):
        check({k for k in closure(seed) if packages[k]["name"].startswith("icu_")}=={pair[n,v] for n in names})
    touched = set()
    for n in git.TREES:
        d = deps(pair[n,"2.2.0"])
        check({k for k in d if packages[k]["name"].startswith("icu_")}==
              {pair[t,"2.2.0"] for t in old.EDGES.get(n,set())})
        touched |= d
    check({pair[n,old.VENDOR[n][0]] for n in git.PATCHES}<=touched)
    print("Frozen product graph: 245 nodes; 7 ICU Git + 7 ICU registry; 9 internal edges; 8 registry patches",flush=True)

def tests(path):
    text = path.read_text()
    results = re.findall(r"^test result: ok\. (\d+) passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;",text,re.M)
    names = re.findall(r"^test (.+) \.\.\. ok$",text,re.M)
    check(len(results)==text.count("test result:")==29 and sum(map(int,results))==len(names)==len(set(names))==801)
    prefix = "transforms::text_crusher::"
    added = {"tests::"+n for n in (
        "short_segments_are_penalized_but_never_merged",
        "cjk_release_capture_preserves_selection_and_all_counts",
        "dense_dispatch_is_based_on_content_not_the_query",
        "dense_limits_and_retrieval_markers_precede_segmentation",
        "dense_config_keeps_its_own_weights_and_coverage_threshold",
        "dense_sparse_lines_and_exact_byte_limits",
        "dense_segment_limit_includes_sparse_fallback_pieces",
    )}|{"dense::reference_unicode::tests::"+n for n in (
        "native_profile_is_transparent","reference_casing_and_word_properties")}
    kept = set(names)-{prefix+n for n in added}
    check(len(kept)==792 and sha256("".join(n+"\n" for n in sorted(kept)).encode()).hexdigest()==
          "5506a2be984843ab2ce13658f59848a6df22aa257b9a39bf35a39e4b62a43e10")
    # The former private helper merged short segments. Its replacement must not.
    prior = kept|{prefix+"tests::short_segments_are_separate_in_the_release_and_merged_in_the_dense_fallback"}
    check(sha256("".join(n+"\n" for n in sorted(prior)).encode()).hexdigest()==
          "357c1c7e43b4d3935f48ea314a6bae5532a7b3f0e14602f144d24cf4c00aab67")
    print("Verified 792 retained test names, one replaced fallback assertion and 8 additional tests.")

def main():
    global phase
    check(sys.flags.isolated and sys.flags.no_site and len(sys.argv)==5)
    action,release = sys.argv[1:3]
    work,compiler = map(Path,sys.argv[3:])
    check(work.is_dir() and work.resolve(strict=True)==work and not work.is_relative_to(ROOT))
    global git
    old,git = load("verify_icu046.py",HELPER),load("verify_icu046_git.py",GIT)
    git.old = old
    if action=="prepare":
        check(not list(work.iterdir()))
        (work/"home").mkdir()
        (work/"cargo-home").mkdir()
    env = old.tools(work,release,compiler)|{
        "CARGO_PROFILE_TEST_DEBUG":"0","GIT_TERMINAL_PROMPT":"0",
        "GIT_CONFIG_GLOBAL":"/dev/null","GIT_CONFIG_NOSYSTEM":"1",
    }
    for parent in [work/"cargo-home",*(p/".cargo" for p in (ROOT,*ROOT.parents))]:
        for f in ("config","config.toml"):
            check(not (parent/f).exists() and not (parent/f).is_symlink())
    check(old.digest(old.read(ROOT/"Cargo.lock"))==LOCK)
    old.locked(old.ADAPTER/"Cargo.lock",old.ADAPTER_LOCK)
    if action=="prepare":
        phase = "lock"
        ids,rows = lock_audit(old,git,work)
        fetch = env.copy()
        del fetch["CARGO_NET_OFFLINE"]
        for path,label,pin in ((ROOT,"root",LOCK),(old.ADAPTER,"adapter",old.ADAPTER_LOCK)):
            phase = "pinned_fetch_"+label
            print("Locked fetch:",label,pin,flush=True)
            old.locked(path/"Cargo.lock",pin)
            git.run(["cargo","fetch","--locked","--manifest-path",str(path/"Cargo.toml")],fetch,ROOT,timeout=360)
            old.locked(path/"Cargo.lock",pin)
        phase = "checkout"
        bases = source_check(old,git,work,env,rows)
        phase = "frozen_metadata"
        data = json.loads(git.run(["cargo","metadata","--frozen","--format-version=1"],env,ROOT))
        metadata(old,git,data,ids,bases)
    elif action=="tests":
        phase = "test_names"
        tests(work.parent/"headroom-tests.log")
    else:
        check(False)
    check(old.digest(old.read(ROOT/"Cargo.lock"))==LOCK)
    old.locked(old.ADAPTER/"Cargo.lock",old.ADAPTER_LOCK)

if __name__=="__main__":
    try:
        main()
    except Exception:
        label = git.stage if phase=="checkout" else phase
        print("Candidate verification stopped at",label,"category:",git.reason if "git" in globals() else "input")
        sys.exit(2)
