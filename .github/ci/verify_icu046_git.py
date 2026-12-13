"""Fresh Cargo Git trial. No path fallback, unlocked Git resolution or product edits."""
from pathlib import Path
from types import ModuleType
from hashlib import sha256
import json, os, re, subprocess, sys, tomllib

ROOT = Path.cwd()
CI = ROOT/".github/ci"
URL = "https://github.com/unicode-org/icu4x"
REV = "ed9cb2a8ac23f90c4042b369de43f1c998aa011c"
SOURCE = f"git+{URL}?rev={REV}#{REV}"
MANIFEST = "a5e543b65e4289ff2b35bbce04f87ff4317738782d11a451e52dbec5b0020f2f"
PILOT_LOCK = "419e84fc26bd0f5b40e1b536c1b50b8ca920b2862dca1bfe31268095bd92a54f"
GIT_LOCK = "175fc95c5c0d5a3c0c86101a0a43292c6c9bdee2a9ab800a3ea7e5b63e04a253"
TREES = {
    "icu_collections": ("components/collections", "c49f422d0a0abc1e617e7f171168ac47a90c477c"),
    "icu_locale": ("components/locale", "0ae85882fa4554211ded9c9523d327eedbee106a"),
    "icu_locale_core": ("components/locale_core", "9e0faaad052f44e7bc58438a3810937b31998cb6"),
    "icu_segmenter": ("components/segmenter", "0c3e57f7582a4e23e7c25f5ffb5a3c06c5d15d2b"),
    "icu_provider": ("provider/core", "f8c939af54921e1ffc8cc240e9388507018869d4"),
    "icu_locale_data": ("provider/data/locale", "16978d3ad4abcdfdc8fc5825cb47663aecdeff2f"),
    "icu_segmenter_data": ("provider/data/segmenter", "c4de1b73f8d95ada79252b14c48568909db07a49"),
}
PATCHES = set("litemap potential_utf tinystr writeable yoke zerofrom zerotrie zerovec".split())
MACROS = set("displaydoc yoke-derive zerofrom-derive zerovec-derive serde_derive".split())
BUILD = {
    "proc-macro2": "26c3ed1bdcc51938a5ddffa89aeac7b333631da8",
    "quote": "50f98cb3bda60408b64c0e88a772486a692f9b07",
    "serde": "3a8f4196cf891f5592ff7564e52343ffc2c95a57",
    "serde_core": "e3b8228efd706e83fc27cdce79e880053da9b1ec",
    **dict.fromkeys(("icu_locale_data","icu_segmenter_data","icu_normalizer_data",
                     "icu_properties_data"),"62e9cb73c569dccc5968e521a9e328709c245aad"),
}
stage = "inputs"
reason = "validation"
old = ModuleType("path_reference")

def check(ok):
    if not ok:
        raise ValueError("invalid evidence")

def run(args, env, cwd, timeout=90):
    global reason
    result = subprocess.run(args,capture_output=True,env=env,cwd=cwd,timeout=timeout)
    errors = result.stderr.lower()
    if result.returncode or (b"patch" in errors and b"was not used" in errors):
        reason = "command"
        for token,label in ((b"was not used","unused_patch"),(b"lock file","lock"),
                            (b"lockfile","lock"),(b"failed to select","resolver"),
                            (b"no matching package","missing_package"),(b"failed to fetch","fetch"),
                            (b"revision","revision"),(b"failed to download","download"),
                            (b"failed to compile","compile"),(b"could not compile","compile")):
            if token in errors:
                reason = label
                break
        raise ValueError("command")
    return result.stdout

def validate_lock(data, pins, git):
    check(old.digest(data)==(GIT_LOCK if git else PILOT_LOCK))
    obj = tomllib.loads(data.decode("ascii"))
    check(set(obj)=={"version","package"} and obj["version"]==4 and len(obj["package"])==46)
    ids = set()
    for pkg in obj["package"]:
        n,v,s = key = pkg["name"],pkg["version"],pkg.get("source")
        check(key not in ids)
        ids.add(key)
        if s==old.REGISTRY:
            check(n in pins and v==old.VENDOR[n][0] and pkg["checksum"]==pins[n])
        else:
            check("checksum" not in pkg)
    want = {(n,"2.2.0",SOURCE if git else None) for n in TREES}
    want |= {(n,v[0],old.REGISTRY) for n,v in old.VENDOR.items()}
    check(ids==want|{(old.PILOT,"0.0.0",None)})
    return ids

def prepare(work, ref, pins):
    root = work/"checkout"
    project = root/".github/ci/icu046-git"
    manifest = old.read(CI/"icu046-git/Cargo.toml")
    check(old.digest(manifest)==MANIFEST and len(manifest)==783 and old.PATHS.keys()==TREES.keys())
    m = tomllib.loads(manifest.decode())
    check(m["patch"]=={URL:{n:"="+old.VENDOR[n][0] for n in PATCHES}})
    old.put(project/"Cargo.toml",manifest)
    probe = old.read(CI/"icu046.rs")
    check(old.digest(probe)=="078cd803bd3c26bd58bbe5fc68de94ed55e5dcbeec1c582b05d84c47d7db5e91")
    old.put(project.parent/"icu046.rs",probe)
    for name,pin in old.SOURCES.items():
        data = old.read(old.ADAPTER/name)
        check(old.blob(data)==pin and old.read(ref/"pilot"/name.replace("src/","engine/"))==data)
        old.put(root/"adapters/text-crusher-046"/name,data)
        if "/" not in name:
            old.put(work/"pilot"/name,data)
    seed = old.read(ref/"pilot/Cargo.lock")
    validate_lock(seed,pins,False)
    line = b'version = "2.2.0"\n'
    source = f'source = "{SOURCE}"\n'.encode()
    check(seed.count(line)==7 and source not in seed)
    locked = seed.replace(line,line+source)
    ids = validate_lock(locked,pins,True)
    check(locked.count(source)==7 and locked.replace(source,b"")==seed)
    old.put(project/"Cargo.lock",locked)
    print("Reversible seed:",PILOT_LOCK,"Git candidate:",GIT_LOCK,"Git source lines: 7",flush=True)
    return project,ids

def inventory(root):
    check(root.resolve(strict=True)==root and root.is_dir())
    items = set()
    for p in root.rglob("*"):
        check(not p.is_symlink())
        if not p.is_dir():
            check(p.is_file())
            items.add(p.relative_to(root).as_posix())
    return items

def git_checkout(home, ref, env):
    global stage
    stage = "git_database"
    db, = (home/"git/db").iterdir()
    check(re.fullmatch("icu4x-[0-9a-f]{16}",db.name) and db.resolve(strict=True)==db)
    checkout, = (home/"git/checkouts").iterdir()
    check(checkout.name==db.name)
    repo, = checkout.iterdir()
    check(repo.resolve(strict=True)==repo and REV.startswith(repo.name) and len(repo.name)>=7)
    def git(*args):
        return run(["git",*args],env,repo).decode().strip()
    stage = "git_origin"
    check(git("remote")=="origin")
    check(git("remote","get-url","origin").rstrip("/") in {str(db),db.as_uri()})
    stage = "git_head"
    check(git("rev-parse","HEAD")==REV)
    check(git("rev-parse","HEAD^{tree}")=="f122cdbd0a3640d7e5314fb9b0918359f2ac0756")
    check(git("rev-parse","HEAD:Cargo.toml")=="83bdecdffcdaa4e531305467b6b7599856092e13")
    check(git("rev-parse","HEAD:Cargo.lock")=="66b2978c6a208cade5baf86bcd4ecc64e0afc18e")
    check(git("rev-parse","HEAD:LICENSE")=="c9be6012c53792604f970ffa54350c31fcbd4b3f")
    stage = "git_clean"
    check(not (repo/".gitmodules").exists() and not re.search("^160000 ",git("ls-files","--stage"),re.M))
    check(git("ls-files","--others").splitlines()==[".cargo-ok"])
    git("diff","--quiet","--no-ext-diff","HEAD","--")
    stage = "git_source_files"
    bases = {}
    count = 0
    for n,(path,sha) in TREES.items():
        check(git("rev-parse","HEAD:"+path)==sha)
        base = bases[n,"2.2.0"] = repo/path
        prior = ref/"icu"/n
        selected = {k for k in inventory(base) if k.startswith(("src/","data/"))
                    or k in ("Cargo.toml","LICENSE","build.rs")}
        expected = {k for k in inventory(prior) if k.startswith(("src/","data/"))
                    or k in ("Cargo.toml.orig","LICENSE","build.rs")}
        check(selected=={k.removesuffix(".orig") for k in expected})
        for key in expected:
            check(old.read(prior/key)==old.read(base/key.removesuffix(".orig")))
            count += 1
    check(count==161)
    return bases

def registry(home, pins):
    global stage
    stage = "registry_inventory"
    index = "index.crates.io-1949cf8c6b5b557f"
    cache,src = (home/"registry"/d/index for d in ("cache","src"))
    stems = {n+"-"+v for n,(v,_) in old.VENDOR.items()}
    check({p.name for p in cache.iterdir()}=={s+".crate" for s in stems})
    check({p.name for p in src.iterdir()}==stems)
    bases = {}
    stage = "registry_archives"
    for n,(v,license_id) in old.VENDOR.items():
        base = bases[n,v] = src/(n+"-"+v)
        files,m = old.archive(cache,n,v,pins[n])
        check(m["package"]["license"]==license_id and inventory(base)==files.keys()|{".cargo-ok"})
        for key,data in files.items():
            check(old.read(base/key)==data)
    return bases

def graph(metadata, git):
    # IDs remain opaque. Normalize only project paths and the seven proven source substitutions.
    pkgs = {p["id"]:p for p in metadata["packages"]}
    nodes = {r["id"]:r for r in metadata["resolve"]["nodes"]}
    check(pkgs.keys()==nodes.keys() and len(pkgs)==len(metadata["packages"])==len(metadata["resolve"]["nodes"]))
    ids = {}
    for key,p in pkgs.items():
        n,v,s = p["name"],p["version"],p["source"]
        if n in TREES and v=="2.2.0":
            check(s==(SOURCE if git else None))
            s = "ICU-2.2"
        ids[key] = n,v,s
    check(len(ids)==len(set(ids.values())))
    shape = {}
    for key,row in nodes.items():
        p = pkgs[key]
        edges = set()
        check(set(row["dependencies"])=={link["pkg"] for link in row["deps"]})
        for link in row["deps"]:
            check(link["dep_kinds"])
            for entry in link["dep_kinds"]:
                check(entry["kind"] in (None,"build"))
                edges.add((link["name"],ids[link["pkg"]],entry["kind"],entry["target"]))
        shape[ids[key]] = (p["license"],frozenset(row["features"]),frozenset(edges))
    return shape

def targets(p, base, project):
    n = p["name"]
    if n==old.PILOT:
        root = project.parents[2]
        expected = {("lib","cjk046"):root/"adapters/text-crusher-046/src/lib.rs",
                    ("bin","proof"):project.parent/"icu046.rs"}
    else:
        kind = "proc-macro" if n in MACROS else "lib"
        expected = {(kind,n.replace("-","_")):base/"src/lib.rs"}
        if n in BUILD:
            check(old.blob(old.read(base/"build.rs"))==BUILD[n])
            expected["custom-build","build-script-build"] = base/"build.rs"
    observed = {}
    for t in p["targets"]:
        kind, = t["kind"]
        if kind in ("test","bench","example","bin") and n!=old.PILOT:
            continue
        src = Path(t["src_path"]).resolve(strict=True)
        check((kind,t["name"]) not in observed and src==expected[kind,t["name"]])
        observed[kind,t["name"]] = src
    check(observed==expected)
    return observed

def compare(reference, result, project, ids, bases, label):
    global stage
    pkgs = {p["id"]:p for p in result["packages"]}
    nodes = {n["id"]:n for n in result["resolve"]["nodes"]}
    root = result["resolve"]["root"]
    check(result["workspace_root"]==str(project) and result["workspace_members"]==[root])
    check(pkgs[root]["name"]==old.PILOT)
    check(graph(reference,False)==graph(result,True))
    # Every resolved package must be locked, even if its feature set is not built.
    stage = "graph_targets_"+label
    by_pair, allowed = {}, {}
    for key,p in pkgs.items():
        pair = n,v = p["name"],p["version"]
        check((*pair,p["source"]) in ids and pair not in by_pair)
        by_pair[pair] = key
        base = bases[pair]
        check(Path(p["manifest_path"])==base/"Cargo.toml" and base.resolve(strict=True)==base)
        allowed[key] = targets(p,base,project)
    stage = "patch_ids_"+label
    patched = {by_pair[n,old.VENDOR[n][0]] for n in PATCHES}
    direct = {k for n in TREES for k in nodes[by_pair[n,"2.2.0"]]["dependencies"]}
    check(patched<=direct and all(pkgs[k]["source"]==old.REGISTRY for k in patched))
    for n in ("yoke","zerofrom","zerovec"):
        derived = n+"-derive"
        check(by_pair[derived,old.VENDOR[derived][0]] in nodes[by_pair[n,old.VENDOR[n][0]]]["dependencies"])
    return by_pair,allowed

def binary(raw, target, pairs, allowed):
    built, scripts, executed = set(),set(),set()
    proof = target/"debug/proof"
    rows = [json.loads(l) for l in raw.splitlines()]
    check(rows[-1]["reason"]=="build-finished" and rows[-1]["success"] is True)
    outputs = []
    for r in rows[:-1]:
        key = r["package_id"]
        check(key in allowed)
        if r["reason"]=="build-script-executed":
            check(("custom-build","build-script-build") in allowed[key])
            check(not r["linked_libs"] and not r["linked_paths"] and not r["env"])
            check("icu4x_custom_data" not in r["cfgs"] and Path(r["out_dir"]).resolve(strict=True).is_relative_to(target))
            executed.add(key)
            continue
        check(r["reason"] in ("compiler-artifact","compiler-message"))
        kind, = r["target"]["kind"]
        name = r["target"]["name"]
        check(Path(r["target"]["src_path"]).resolve(strict=True)==allowed[key][kind,name])
        if r["reason"]=="compiler-message":
            continue
        check(not r["profile"]["test"])
        if kind=="custom-build":
            scripts.add(key)
        if kind=="lib":
            built.add(key)
        if r["executable"]:
            check(kind=="bin" and name=="proof" and key==pairs[old.PILOT,"0.0.0"])
            outputs.append(Path(r["executable"]))
    check(outputs==[proof] and scripts==executed)
    for n,v in [*[(k,"2.2.0") for k in TREES],*[(k,"2.4.0") for k in old.MODERN],
                ("idna","1.1.0"),("regex","1.13.1"),(old.PILOT,"0.0.0")]:
        check(pairs[n,v] in built)
    check({pairs[n,"2.2.0"] for n in TREES if n.endswith("_data")}<=executed)
    data = old.read(proof,64*1024**2)
    check(data.startswith(b"\x7fELF"))
    return proof,old.digest(data),len(scripts)

def main():
    global stage
    check(sys.flags.isolated and sys.flags.no_site and len(sys.argv)==5)
    work,ref,a,b = map(Path,sys.argv[1:])
    check(all(p.is_dir() and p.resolve(strict=True)==p for p in (work,ref,a,b)))
    check(work!=ref and not list(work.iterdir()) and "ICU4X_DATA_DIR" not in os.environ)
    check(all(not p.is_relative_to(ROOT) for p in (work,ref)))
    helper = CI/"verify_icu046.py"
    code = helper.read_bytes()
    check(helper.resolve(strict=True)==helper and sha256(code).hexdigest()==
          "5427c3d54e26c7dce8441bb7207a93c1ba408cf284b2f82da2704038e53a128b")
    exec(compile(code,str(helper),"exec"),old.__dict__)
    registry_lock = old.locked(ROOT/"Cargo.lock",old.ROOT_LOCK)
    old.locked(old.ADAPTER/"Cargo.lock",old.ADAPTER_LOCK)
    pins = {p["name"]:p["checksum"] for p in registry_lock
            if p.get("source")==old.REGISTRY and p["name"] in old.VENDOR
            and p["version"]==old.VENDOR[p["name"]][0]}
    check(pins.keys()==old.VENDOR.keys())
    stage = "seed"
    project,ids = prepare(work,ref,pins)
    home = work/"cargo-home"
    home.mkdir()
    (work/"home").mkdir()
    manifest = project/"Cargo.toml"
    lock = project/"Cargo.lock"
    for directory in [home,*[d/".cargo" for d in (project,*project.parents)]]:
        for name in ("config","config.toml"):
            check(not (directory/name).exists() and not (directory/name).is_symlink())
    stage = "toolchains"
    git_env = {"GIT_TERMINAL_PROMPT":"0","GIT_CONFIG_GLOBAL":"/dev/null","GIT_CONFIG_NOSYSTEM":"1"}
    envs = {r:old.tools(work,r,bindir)|git_env for r,bindir in zip(old.TOOLCHAINS,(a,b),strict=True)}
    stage = "locked_fetch"
    fetch = envs["1.89.0"].copy()
    del fetch["CARGO_NET_OFFLINE"]
    run(["cargo","fetch","--locked","--manifest-path",str(manifest)],fetch,project,timeout=360)
    stage = "fetched_lock"
    check(validate_lock(old.read(lock),pins,True)==ids)
    print("Accepted by cargo fetch --locked:",GIT_LOCK,flush=True)
    git = git_checkout(home,ref,envs["1.89.0"])
    packages = registry(home,pins)
    bases = git|packages|{(old.PILOT,"0.0.0"):project}
    print("Git revision:",REV,"subtrees: 7; matching files: 161; registry archives: 38",flush=True)
    plans = []
    for (release,env),bindir in zip(envs.items(),(a,b),strict=True):
        original = old.tools(ref,release,bindir)
        for profile in ("native","projected"):
            label = release+"-"+profile
            args = ["--features","reference-unicode18"] if profile=="projected" else []
            meta = ["cargo","metadata","--frozen","--format-version=1",*args]
            stage = "path_graph_"+label
            reference = json.loads(run(meta,original,ref/"pilot"))
            old.audit_graph(ref,pins,reference,bool(args))
            check(old.digest(old.read(ref/"pilot/Cargo.lock"))==PILOT_LOCK)
            stage = "git_graph_"+label
            resolved = json.loads(run(meta+["--manifest-path",str(manifest)],env,project))
            stage = "graph_comparison_"+label
            pairs,allowed = compare(reference,resolved,project,ids,bases,label)
            check(old.digest(old.read(lock))==GIT_LOCK)
            print("Equivalent graph:",label,"resolved:",len(pairs),"Git: 7; registry patches: 8",flush=True)
            plans.append((label,env,args,pairs,allowed))
    artifacts = {}
    for label,env,args,pairs,allowed in plans:
        target = work/("target-"+label)
        stage = "build_"+label
        check(not target.exists() and old.digest(old.read(lock))==GIT_LOCK)
        stream = run(["cargo","build","--frozen","--manifest-path",str(manifest),
                      "--bin","proof","--target-dir",str(target),
                      "--message-format=json-render-diagnostics",*args],env,project,timeout=300)
        stage = "artifacts_"+label
        path,pin,scripts = binary(stream,target,pairs,allowed)
        artifacts[label] = path,pin
        print("Built Git proof:",label,"sha256:",pin,"build-script packages:",scripts,flush=True)
    stage = "integrity"
    check(len(artifacts)==4 and old.digest(old.read(lock))==GIT_LOCK)
    check(old.digest(old.read(manifest))==MANIFEST and git_checkout(home,ref,envs["1.89.0"])==git)
    check(registry(home,pins)==packages)
    stage = "pilot_inputs"
    for name,pin in old.SOURCES.items():
        check(old.blob(old.read(work/"checkout/adapters/text-crusher-046"/name))==pin)
    check(old.read(project.parent/"icu046.rs")==old.read(CI/"icu046.rs"))
    stage = "runtime"
    old.runtime(work,artifacts)
    stage = "final_pins"
    old.locked(ROOT/"Cargo.lock",old.ROOT_LOCK)
    old.locked(old.ADAPTER/"Cargo.lock",old.ADAPTER_LOCK)
    print("CI-only Git lock candidate. No default, packaging, or broad corpus comparison.")

if __name__=="__main__":
    try:
        main()
    except Exception as err:
        if isinstance(err,subprocess.TimeoutExpired):
            reason = "timeout"
        print("ICU Git trial failed at",old.stage if stage=="runtime" else stage,"category:",reason)
        sys.exit(2)
