"""CI-only co-link check: isolated ICU 2.2 paths plus the root IDNA stack."""
from hashlib import sha1, sha256
from pathlib import Path, PurePosixPath
import gzip, io, json, os, re, subprocess, sys, tarfile, tomllib

ROOT = Path.cwd()
ADAPTER = ROOT / "adapters/text-crusher-046"
CI = ROOT / ".github/ci"
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
ROOT_LOCK = "4b26536ee23f66e57cca18ddd41036b0b2bd47895e59c75761f7992a843dded0"
ADAPTER_LOCK = "9309602a5b4e6d55a8062a3befca5276a3e75aea5f3acd594f6c3e75a79fcaf3"
FIXTURE = "9407416a13dc3c544e607bfbe84973b2a14a8f634e07cf9e536d3b8fb28e2301"
TOOLCHAINS = {
    "1.89.0": ("29483883eed69d5fb4db01964cdf2af4d86e9cb2", "c24e1064277fe51ab72011e2612e556ac56addf7"),
    "1.100.1": ("20ddd01716a87c0fcf06ae4752d85a4abc15bcdf", "3acc79c0c841844675bc53a605922dbfc441e750"),
}
SOURCES = {
    "LICENSE-APACHE": "6ee2620b190c4340d3f18e4ccc5ee111847b1ee3",
    "LICENSE-UNICODE": "c9be6012c53792604f970ffa54350c31fcbd4b3f",
    "LICENSE-UNICODE-RUST": "ee8e69b233293872fcb4d6d4930ec196b63626e7",
    "NOTICE": "8d29b121972210d72e5cf7787e6bd9bc10d1f6ce",
    "THIRD-PARTY": "dec6f3a8f3169b67667137a40494d385458fc616",
    "src/config.rs": "657d2ffa713d2d57b97280047a879916763911fb",
    "src/crusher.rs": "30077003c129925ed10b49a162aa4c841add59b6",
    "src/lib.rs": "91f14b7ff409dacd0db8d0b726cb6215b2ef717e",
    "src/main.rs": "2803038d4356055a2d626fe7f218142b066c16ca",
    "src/reference_unicode.rs": "244a5c764e1937e7d7ee02bb41f123ca73762e1c",
    "src/relevance/base.rs": "d5b2bedafbe8ac1f9874970f70407b426020ade4",
    "src/relevance/bm25.rs": "7477951f5a40ca89d4a0061f97a768e0dcd3747b",
    "src/unicode_delta.rs": "16e537709e63b2f05d80bf3a0503e385ea9e0a3d",
}
PATHS = {
    "icu_collections": "2984d1cd16c883d7935b9e07e44071dca8d917fd52ecc02c04d5fa0b5a3f191c",
    "icu_locale": "d5a396343c7208121dc86e35623d3dfe19814a7613cfd14964994cdc9c9a2e26",
    "icu_locale_core": "92219b62b3e2b4d88ac5119f8904c10f8f61bf7e95b640d25ba3075e6cac2c29",
    "icu_locale_data": "d5fdcc9ac77c6d74ff5cf6e65ef3181d6af32003b16fce3a77fb451d2f695993",
    "icu_provider": "139c4cf31c8b5f33d7e199446eff9c1e02decfc2f0eec2c8d71f65befa45b421",
    "icu_segmenter": "5c0794db0b1a86193ac9c48768d0e6c52c54448e0870ad87907d456ee0dac964",
    "icu_segmenter_data": "e4a2c462a4d927d512f5f882a033ddd62f33a05bb9f230d98f736ac3dc85938f",
}
EDGES = {
    "icu_segmenter": {"icu_collections","icu_locale","icu_provider","icu_segmenter_data"},
    "icu_locale": {"icu_collections","icu_locale_core","icu_provider","icu_locale_data"},
    "icu_provider": {"icu_locale_core"},
}
# This is a subset of the root lock, not of the standalone adapter's lock.
VENDOR = {
    "aho-corasick": ("1.1.5", "Unlicense OR MIT"),
    "displaydoc": ("0.2.7", "MIT OR Apache-2.0"),
    "icu_collections": ("2.4.0", "Unicode-3.0"),
    "icu_locale_core": ("2.4.0", "Unicode-3.0"),
    "icu_normalizer": ("2.4.0", "Unicode-3.0"),
    "icu_normalizer_data": ("2.4.0", "Unicode-3.0"),
    "icu_properties": ("2.4.0", "Unicode-3.0"),
    "icu_properties_data": ("2.4.0", "Unicode-3.0"),
    "icu_provider": ("2.4.0", "Unicode-3.0"),
    "idna": ("1.1.0", "MIT OR Apache-2.0"),
    "idna_adapter": ("1.2.2", "Apache-2.0 OR MIT"),
    "litemap": ("0.8.3", "Unicode-3.0"),
    "memchr": ("2.8.3", "Unlicense OR MIT"),
    "potential_utf": ("0.1.6", "Unicode-3.0"),
    "proc-macro2": ("1.0.107", "MIT OR Apache-2.0"),
    "quote": ("1.0.47", "MIT OR Apache-2.0"),
    "regex": ("1.13.1", "MIT OR Apache-2.0"),
    "regex-automata": ("0.4.18", "MIT OR Apache-2.0"),
    "regex-syntax": ("0.8.11", "MIT OR Apache-2.0"),
    "serde": ("1.0.229", "MIT OR Apache-2.0"),
    "serde_core": ("1.0.229", "MIT OR Apache-2.0"),
    "serde_derive": ("1.0.229", "MIT OR Apache-2.0"),
    "smallvec": ("1.16.4", "MIT OR Apache-2.0"),
    "stable_deref_trait": ("1.2.1", "MIT OR Apache-2.0"),
    "syn": ("3.0.9", "MIT OR Apache-2.0"),
    "synstructure": ("0.14.0", "MIT"),
    "tinystr": ("0.8.5", "Unicode-3.0"),
    "unicode-ident": ("1.0.27", "(MIT OR Apache-2.0) AND Unicode-3.0"),
    "utf8_iter": ("1.1.0", "Apache-2.0 OR MIT"),
    "utf_types": ("1.0.0", "Apache-2.0 OR MIT"),
    "writeable": ("0.6.4", "Unicode-3.0"),
    "yoke": ("0.8.4", "Unicode-3.0"),
    "yoke-derive": ("0.8.4", "Unicode-3.0"),
    "zerofrom": ("0.1.8", "Unicode-3.0"),
    "zerofrom-derive": ("0.1.8", "Unicode-3.0"),
    "zerotrie": ("0.2.5", "Unicode-3.0"),
    "zerovec": ("0.11.9", "Unicode-3.0"),
    "zerovec-derive": ("0.11.7", "Unicode-3.0"),
}
MODERN = {n for n in VENDOR if n.startswith("icu_")}
PILOT = "cjk046-proof"
stage = "inputs"

def check(ok):
    if not ok:
        raise ValueError("invalid evidence")

def digest(data):
    return sha256(data).hexdigest()

def blob(data):
    return sha1(b"blob " + str(len(data)).encode() + b"\0" + data).hexdigest()

def read(path, cap=16*1024**2):
    check(path.is_file() and path.resolve(strict=True) == path and path.stat().st_size <= cap)
    return path.read_bytes()

def put(path, data):
    path.parent.mkdir(parents=True,exist_ok=True)
    with path.open("xb") as out:
        out.write(data)
    check(read(path) == data)

def locked(path, expected):
    raw = read(path)
    check(digest(raw) == expected)
    return tomllib.loads(raw.decode())["package"]

def command(args, env, cwd, timeout=90, **kw):
    result = subprocess.run(args,env=env,cwd=cwd,timeout=timeout,capture_output=True,**kw)
    check(result.returncode == 0)
    return result.stdout

def archive(cache, name, version, pin):
    prefix = name+"-"+version
    packed = read(cache/(prefix+".crate"),4*1024**2)
    check(digest(packed) == pin)
    limit = 16*1024**2
    with gzip.GzipFile(fileobj=io.BytesIO(packed)) as source:
        data = source.read(limit+1)
    check(len(data) <= limit)
    files = {}
    with tarfile.open(fileobj=io.BytesIO(data),mode="r:") as tar:
        for item in tar:
            path = PurePosixPath(item.name)
            check(item.type == tarfile.REGTYPE and item.sparse is None and not item.linkname)
            check(re.fullmatch(r"[A-Za-z0-9_.+/-]{1,120}",item.name) and str(path)==item.name)
            check(len(path.parts)>1 and path.parts[0]==prefix and ".." not in path.parts)
            key = str(path.relative_to(prefix))
            check(key not in files and key!=".cargo-checksum.json")
            check(0 <= item.size <= 6*1024**2 and len(files)<200)
            files[key] = tar.extractfile(item).read()
            check(len(files[key])==item.size)
    m = tomllib.loads(files["Cargo.toml"].decode())
    p = m["package"]
    check((p["name"],p["version"]) == (name,version))
    return files, m

def path_source(name, files, manifest):
    data = name.endswith("_data")
    vcs = "components/"+name[4:]
    if data:
        vcs = "provider/data/"+name[4:-5]
    if name == "icu_provider":
        vcs = "provider/core"
    rev = ("ed9cb2a8ac23f90c4042b369de43f1c998aa011c" if name.startswith("icu_segmenter")
           else "c9fac4e625ccb2c6a7aa35079fff9709db4385ac")
    check(json.loads(files[".cargo_vcs_info.json"]) == {"git":{"sha1":rev},"path_in_vcs":vcs})
    p = manifest["package"]
    check(p["rust-version"] == "1.86" and p["license"] == "Unicode-3.0")
    check(blob(files["LICENSE"]) == "c9be6012c53792604f970ffa54350c31fcbd4b3f")
    check(p["build"] == ("build.rs" if data else False) and ("build.rs" in files)==data)
    if data:
        check(blob(files["build.rs"])=="62e9cb73c569dccc5968e521a9e328709c245aad")
    if name=="icu_segmenter_data":
        check(blob(files["data/segmenter_dictionary_auto_v1.rs.data"])=="c5a8a165639e6b70bc12558b19fb6e427abe4f84")
        check(blob(files["data/segmenter_dictionary_extended_v1.rs.data"])=="689ee7ae59d0890ede9e93db172e11f75624f5e9")
    edges = EDGES.get(name,set())
    check({key for key in manifest.get("dependencies",{}) if key.startswith("icu_")} == edges)
    text = files["Cargo.toml"].decode()
    for target in sorted(edges):
        header = "[dependencies."+target+"]\n"
        check(text.count(header)==1 and "path" not in manifest["dependencies"][target])
        text = text.replace(header,header+'path = "../'+target+'"\n')
        manifest["dependencies"][target]["path"] = "../"+target
    check(tomllib.loads(text)==manifest)
    files["Cargo.toml"] = text.encode()
    print("ICU path archive:",name,PATHS[name],"vcs:",rev,flush=True)
    return len(edges)

def stage_sources(work, cache):
    global stage
    stage = "archives"
    registry = locked(ROOT/"Cargo.lock",ROOT_LOCK)
    adapter = locked(ADAPTER/"Cargo.lock",ADAPTER_LOCK)
    old = {p["name"]:p["checksum"] for p in adapter
           if p.get("source")==REGISTRY and p["version"]=="2.2.0" and p["name"].startswith("icu_")}
    check(old==PATHS)
    edges = 0
    for name,pin in PATHS.items():
        files,m = archive(cache,name,"2.2.0",pin)
        edges += path_source(name,files,m)
        for key,data in files.items():
            put(work/"icu"/name/key,data)
    check(edges==9)
    stage = "root_subset"
    pins = {}
    for name,(version,license_id) in VENDOR.items():
        row, = [p for p in registry if p["name"]==name and p["version"]==version]
        check(row["source"]==REGISTRY and re.fullmatch("[a-f0-9]{64}",row["checksum"]))
        pin = pins[name] = row["checksum"]
        files,m = archive(cache,name,version,pin)
        check(m["package"]["license"]==license_id)
        base = work/"vendor"/(name+"-"+version)
        for key,data in files.items():
            put(base/key,data)
        receipt = {"files":{key:digest(data) for key,data in files.items()},"package":pin}
        put(base/".cargo-checksum.json",json.dumps(receipt,sort_keys=True).encode())
    stage = "inputs"
    pilot = work/"pilot"
    for name,expected in SOURCES.items():
        data = read(ADAPTER/name)
        check(blob(data)==expected)
        put(pilot/name.replace("src/","engine/"),data)
    for src,dest,pin in (
        ("icu046.toml","Cargo.toml","6884f76ed441dd4c81eb26e528f61e36955522c9230c3263d3261a79bf2216d9"),
        ("icu046.rs","proof.rs","078cd803bd3c26bd58bbe5fc68de94ed55e5dcbeec1c582b05d84c47d7db5e91"),
    ):
        data = read(CI/src)
        check(digest(data)==pin)
        put(pilot/dest,data)
    put(pilot/"Cargo.lock",read(ROOT/"Cargo.lock"))
    check(digest(read(pilot/"Cargo.lock"))==ROOT_LOCK)
    # Fresh, credential-free Cargo home. Registry source bytes have not been edited.
    config = ('[source.crates-io]\nreplace-with="reviewed"\n[source.reviewed]\ndirectory='
              + json.dumps(str(work/"vendor")) + '\n[net]\noffline=true\n')
    put(work/"cargo-home/config.toml",config.encode())
    for parent in (pilot,*pilot.parents):
        for name in ("config","config.toml"):
            path = parent/".cargo"/name
            check(not path.exists() and not path.is_symlink())
    print("Verified root registry subset:",len(pins),"path crates:",len(PATHS),"path edges:",edges,
          "lock seeds:",ROOT_LOCK,ADAPTER_LOCK,flush=True)
    return pins

def audit_graph(work, pins, metadata, projected):
    # Lock identities and resolved node IDs are independent checks.
    local = {**dict.fromkeys(PATHS,"2.2.0"),PILOT:"0.0.0"}
    pkgs = tomllib.loads(read(work/"pilot/Cargo.lock").decode())["package"]
    locked_ids = set()
    for pkg in pkgs:
        n,v,s = key = (pkg["name"],pkg["version"],pkg.get("source"))
        check(key not in locked_ids)
        locked_ids.add(key)
        if s is None:
            check(n in local and local[n]==v and "checksum" not in pkg)
        else:
            check(s==REGISTRY and n in VENDOR and v==VENDOR[n][0] and pkg["checksum"]==pins[n])
    check({n for n,v,s in locked_ids if s is None}==local.keys())
    check({n for n,v,s in locked_ids if s and n.startswith("icu_")}==MODERN)
    check({n for n,v,s in locked_ids if s} & local.keys()=={"icu_collections","icu_locale_core","icu_provider"})
    packages = {p["id"]:p for p in metadata["packages"]}
    nodes = {n["id"]:n for n in metadata["resolve"]["nodes"]}
    check(len(packages)==len(metadata["packages"])==len(nodes)==len(metadata["resolve"]["nodes"]))
    check(metadata["workspace_root"]==str(work/"pilot") and nodes.keys()==packages.keys())
    by_pair = {}
    for key,p in packages.items():
        name,version,source = p["name"],p["version"],p["source"]
        check((name,version,source) in locked_ids and (name,version) not in by_pair)
        by_pair[name,version] = key
        if source:
            base = work/"vendor"/(name+"-"+version)
            license_id = VENDOR[name][1]
        else:
            base = work/"pilot" if name==PILOT else work/"icu"/name
            license_id = "Apache-2.0" if name==PILOT else "Unicode-3.0"
        check(p["license"]==license_id and p["manifest_path"]==str(base/"Cargo.toml"))
        check(Path(p["manifest_path"]).resolve(strict=True)==base/"Cargo.toml")
    root = by_pair[PILOT,"0.0.0"]
    check(metadata["workspace_members"]==[root] and metadata["resolve"]["root"]==root)
    check(nodes[root]["features"]==(["reference-unicode18"] if projected else []))
    def direct(name, version):
        return set(nodes[by_pair[name,version]]["dependencies"])
    check(direct(PILOT,"0.0.0")=={by_pair["idna","1.1.0"],by_pair["regex","1.13.1"],
                                by_pair["icu_segmenter","2.2.0"]})
    check(by_pair["idna_adapter","1.2.2"] in direct("idna","1.1.0"))
    check(direct("idna_adapter","1.2.2")=={by_pair[n,"2.4.0"] for n in ("icu_normalizer","icu_properties")})
    for name in PATHS:
        observed = {k for k in direct(name,"2.2.0") if packages[k]["name"].startswith("icu_")}
        check(observed=={by_pair[n,"2.2.0"] for n in EDGES.get(name,set())})
    check(nodes[by_pair["icu_segmenter","2.2.0"]]["features"]==["compiled_data"])
    def closure(seed):
        pending = [seed]
        seen = set()
        while pending:
            key = pending.pop()
            if key not in seen:
                seen.add(key)
                pending.extend(nodes[key]["dependencies"])
        return seen
    check(closure(root)==nodes.keys())
    for start,names,version in (("idna",MODERN,"2.4.0"),("icu_segmenter",PATHS,"2.2.0")):
        expected = {by_pair[n,version] for n in names}
        seed = by_pair[start,"1.1.0" if start=="idna" else "2.2.0"]
        check({k for k in closure(seed) if packages[k]["name"].startswith("icu_")}==expected)
    return by_pair

def tools(work, release, bindir):
    env = {"PATH":str(bindir)+":/usr/bin:/bin","HOME":str(work/"home"),"LANG":"C",
           "CARGO_HOME":str(work/"cargo-home"),"CARGO_NET_OFFLINE":"true",
           "CARGO_PROFILE_DEV_DEBUG":"0","CARGO_INCREMENTAL":"0","CARGO_TERM_COLOR":"never"}
    rust, cargo = TOOLCHAINS[release]
    for cmd,rev in (("rustc",rust),("cargo",cargo)):
        path = bindir/cmd
        check(path.resolve(strict=True)==path and path.is_file() and os.access(path,os.X_OK))
        lines = command([str(path),"-Vv"],env,work).decode().splitlines()
        check(lines[0].startswith(cmd+" "+release+" (") and "commit-hash: "+rev in lines)
        check("host: x86_64-unknown-linux-gnu" in lines)
    print("Co-link toolchain:",release,"rustc:",rust,"cargo:",cargo,flush=True)
    return env

def build(work, cache, bins):
    global stage
    pins = stage_sources(work,cache)
    stage = "compiler"
    envs = {release:tools(work,release,bindir) for release,bindir in zip(TOOLCHAINS,bins,strict=True)}
    pilot = work/"pilot"
    lock = pilot/"Cargo.lock"
    stage = "seed_resolution"
    meta = ["cargo","metadata","--format-version=1"]
    initial = command(meta+["--offline"],envs["1.89.0"],pilot)
    stage = "seed_graph"
    audit_graph(work,pins,json.loads(initial),False)
    lock_hash = digest(read(lock))
    print("Pilot lock:",lock_hash,"metadata:",digest(initial),flush=True)
    plans = []
    for release,env in envs.items():
        for profile in ("native","projected"):
            args = ["--features","reference-unicode18"] if profile=="projected" else []
            label = release+"-"+profile
            stage = "frozen_resolution_"+label
            raw = command(meta+["--frozen",*args],env,pilot)
            stage = "frozen_graph_"+label
            identities = audit_graph(work,pins,json.loads(raw),bool(args))
            check(digest(read(lock))==lock_hash)
            print("Verified graph:",label,"ICU 2.2 paths: 7; ICU 2.4 registry: 7; metadata:",digest(raw),flush=True)
            plans.append((env,label,args,identities))
    artifacts = {}
    for env,label,args,identities in plans:
        stage = "frozen_build_"+label
        target = work/("target-"+label)
        check(not target.exists() and digest(read(lock))==lock_hash)
        stream = command(["cargo","build","--frozen","--bin","proof","--target-dir",str(target),
                          "--message-format=json-render-diagnostics",*args],env,pilot,timeout=300)
        stage = "binary_"+label
        rows = [json.loads(line) for line in stream.splitlines()]
        check(rows[-1].get("reason")=="build-finished" and rows[-1]["success"] is True)
        built = [r for r in rows if r.get("reason")=="compiler-artifact"]
        linked = {r["package_id"] for r in built if "lib" in r["target"]["kind"]}
        for name,version in [*[(n,"2.2.0") for n in PATHS],*[(n,"2.4.0") for n in MODERN],
                             ("idna","1.1.0"),("regex","1.13.1"),(PILOT,"0.0.0")]:
            check(identities[name,version] in linked)
        exe, = [r for r in built if r["target"]["name"]=="proof" and r["executable"]]
        artifact = target/"debug/proof"
        check(exe["package_id"]==identities[PILOT,"0.0.0"] and exe["executable"]==str(artifact))
        check(exe["target"]["kind"]==["bin"] and not exe["profile"]["test"])
        data = read(artifact,64*1024**2)
        check(data.startswith(b"\x7fELF") and digest(read(lock))==lock_hash)
        artifacts[label] = (artifact,digest(data))
        print("Built:",label,"bytes:",len(data),"sha256:",digest(data),flush=True)
    return artifacts,lock_hash

def fixture():
    raw = read(ADAPTER/"tests/fixtures/unicode_d46b3fb761b1.json")
    check(digest(raw)==FIXTURE)
    obj = json.loads(raw)
    check(obj["transform"]=="text_crusher" and obj["label"]=="unicode")
    check(set(obj["input"])=={"content","context","target_ratio"})
    check(set(obj["output"])=={"compressed","original_tokens","compressed_tokens",
                               "compression_ratio","total_segments","kept_segments"})
    print("Frozen fixture:",FIXTURE,flush=True)
    return {"case/"+k:str(value).encode() for k,value in (obj["input"]|obj["output"]).items()}

def runtime(work, artifacts):
    global stage
    stage = "runtime_inputs"
    env = {"PATH":"/usr/bin:/bin","HOME":str(work/"home"),"LANG":"C"}
    files = fixture()
    # Only the system dynamic loader and ordinary Rust runtime dependencies.
    for name in ("libc.so.6","libgcc_s.so.1","libm.so.6","ld-linux-x86-64.so.2"):
        host = Path("/usr/lib/x86_64-linux-gnu")/name
        check(host.stat().st_uid==0 and not host.stat().st_mode & 0o022)
        folder = "lib64/" if name.startswith("ld-") else "lib/x86_64-linux-gnu/"
        files[folder+name] = read(host)
    for label,(artifact,pin) in artifacts.items():
        data = read(artifact,64*1024**2)
        check(digest(data)==pin)
        files["bin/"+label] = data
    for name in ("LICENSE-APACHE","LICENSE-UNICODE","LICENSE-UNICODE-RUST","NOTICE","THIRD-PARTY"):
        files["notices/"+name] = read(work/"pilot"/name)
    archive = work/"runtime.tar"
    with tarfile.open(archive,"x") as tar:
        for name,data in sorted(files.items()):
            info = tarfile.TarInfo(name)
            info.mode = 0o555 if name.startswith(("bin/","lib")) else 0o444
            info.size = len(data)
            tar.addfile(info,io.BytesIO(data))
    stage = "runtime_image"
    with archive.open("rb") as fp:
        image = command(["docker","image","import","-"],env,work,stdin=fp).decode().strip()
    check(re.fullmatch("sha256:[a-f0-9]{64}",image))
    for label in artifacts:
        stage = "isolated_"+label
        result = subprocess.run([
            "docker","run","--rm","--pull=never","--network=none","--read-only",
            "--user=65534:65534","--cap-drop=ALL","--security-opt=no-new-privileges",
            "--pids-limit=32","--memory=256m","--cpus=1",image,"/bin/"+label,
        ],env=env,cwd=work,capture_output=True,timeout=30)
        check(result.returncode==0 and not result.stderr and
              result.stdout==b"PASS idna-nfc=2 fixture=unicode_d46b3fb761b1 fields=6\n")
        print("Isolated proof:",label,"IDNA NFC: 2; single CJK fixture fields: 6",flush=True)

def main():
    global stage
    check(sys.flags.isolated and sys.flags.no_site and len(sys.argv)==5)
    work,cache,a,b = map(Path,sys.argv[1:])
    check(all(p.is_dir() and p.resolve(strict=True)==p for p in (work,cache,a,b)))
    check(not work.is_relative_to(ROOT) and not list(work.iterdir()))
    check("ICU4X_DATA_DIR" not in os.environ)
    (work/"home").mkdir()
    artifacts,lock_hash = build(work,cache,[a,b])
    check(len(artifacts)==4)
    runtime(work,artifacts)
    stage = "final_pins"
    check(digest(read(work/"pilot/Cargo.lock"))==lock_hash)
    locked(ROOT/"Cargo.lock",ROOT_LOCK)
    locked(ADAPTER/"Cargo.lock",ADAPTER_LOCK)
    print("Library co-link experiment only. No default or broad corpus comparison.")

if __name__=="__main__":
    try:
        main()
    except Exception:
        print("ICU co-link check failed at",stage)
        sys.exit(2)
