"""Bounded, raw six-field differential. Neither process selects a worker."""
from collections import Counter
from pathlib import Path
from types import ModuleType
import hashlib, io, json, re, runpy, struct, subprocess, sys, tarfile, tempfile

ROOT = Path.cwd()
CI = ROOT/".github/ci"
RELEASE = "af9f752c802aa9f249aa5be89e10f3f6bccb5623"
TREE = "64d70561e911eae65e87b7532b8942c4ae2cc030"
LOCK = "a219f4f98bb27154e096fea96c4ce3eeaf823fe897de26cea8acce9c46e407e5"
CANDIDATE = "31c32efac1caee76559c0ae449d41cfc5c6bc10d84ce837e30c4c6fb3a7e2a81"
CORPUS = "ba9c90d60102beb1e84b50468f28e4b6bd94cb3788fe78fd10428fbb8b710c61"
DRIVER = "8ffa037dca256e881a484d98c566b05e4cd69f5a75aca5eccd957b72a23b6017"
GROUPS = {"plain-197":197,"extra-96":96,"CJK-321":321,"extended-433":433}
FIELDS = ("compressed","original_tokens","compressed_tokens","compression_ratio","kept_segments","total_segments")
phase = "inputs"
helper = ModuleType("pilot")

def check(value):
    if not value:
        raise ValueError("invalid evidence")

def source(work, env):
    global phase
    phase = "official_checkout"
    repo = work/"reference"
    repo.mkdir()
    def git(*args):
        return helper.command(["git",*args],env,repo,timeout=180).strip()
    git("init","-q")
    git("fetch","--no-tags","--depth=1","https://github.com/headroomlabs-ai/headroom.git",RELEASE)
    check(git("rev-parse","FETCH_HEAD")==RELEASE.encode())
    check(git("rev-parse","FETCH_HEAD^{tree}")==TREE.encode())
    git("checkout","--detach","-q",RELEASE)
    rows = git("ls-files","--stage","-z").split(b"\0")
    check(len(rows)==2974 and not rows[-1] and all(r.startswith((b"100644 ",b"100755 ")) for r in rows[:-1]))
    git("diff","--no-ext-diff","--quiet","HEAD","--")
    helper.locked(repo/"Cargo.lock",LOCK)
    for root in (repo,*repo.parents):
        for name in ("config","config.toml"):
            check(not (root/".cargo"/name).exists())
    print("Official raw source:",RELEASE,"tree:",TREE,"lock:",LOCK,flush=True)
    return repo

def refusal_controls():
    base = "".join(f"東京で配送番号 {i} を確認しました。" for i in range(40))
    for name,content,query in [
        ("segments","界\n"*8192+"界",""),
        ("sparse-fallback","界\n"*8191+"界"*61,""),
        ("oversize-content","界"*43691,""),
        ("oversize-query",base,"x"*1025),
        ("marked",base+"<<ccr:123456789abc>>",""),
    ]:
        yield name,dict(content=content,context=query,target_ratio=0.4)

def corpus(repo):
    verify = runpy.run_path(str(ROOT/"adapters/text-crusher-046/verify_unicode.py"))
    records = list(verify["corpus"](repo))
    raw = b"".join(json.dumps(r[2]).encode()+b"\n" for r in records)
    check(len(records)==1046 and len(raw)==2975696 and helper.digest(raw)==CORPUS)
    check(Counter(g for gs,*_ in records for g in gs)==GROUPS)
    check([n for gs,n,*_ in records if len(gs)!=1]==["unicode_d46b3fb761b1"])
    check(sum(c is not None for *_,c in records)==6)
    check(len({n for _,n,*_ in records})==1046)
    entries = [(r["content"],r["context"],r["target_ratio"]) for _,_,r,_ in records]
    check(len(set(entries))==1046 and len({t for t,_,_ in entries})==229)
    check(len({(t,q,max(0.05,min(1.0,0.5 if v is None else v))) for t,q,v in entries})==950)
    check(max(len(t.encode()) for t,_,_ in entries)==12326 and max(len(q.encode()) for _,q,_ in entries)==45)
    synthetic = list(runpy.run_path(str(CI/"verify_dense_routes_046.py"))["http_cases"]())
    check([n for n,_,_ in synthetic]==["mixed-query","mixed-empty","mixed-large"])
    records += [(("http",),n,r,body) for n,r,body in synthetic]
    records += [(("controls",),n,r,None) for n,r in refusal_controls()]
    check(len(records)==1054 and len({tuple(r[k] for k in ("content","context","target_ratio"))
                                      for _,_,r,_ in records})==1054)
    data = bytearray()
    for _,_,r,_ in records:
        check(set(r)=={"content","context","target_ratio"})
        check(len(r["content"].encode())<=131073 and len(r["context"].encode())<=1025)
        v = r["target_ratio"]
        for s in ("-" if v is None else str(v),r["context"],r["content"]):
            check("\0" not in s)
            data += s.encode()+b"\0"
    check(len(data)==1840456 and len(data)<=2*1024**2)
    check(helper.digest(data)=="11cbf78964c4149cb323174039095dcbda5ff0b063aaec476ae4fee5859433c4")
    return records,bytes(data)

def build(work, repo, env):
    global phase
    target = work/"reference-target"
    phase = "locked_reference_fetch"
    fetch = env.copy()
    del fetch["CARGO_NET_OFFLINE"]
    helper.command(["cargo","fetch","--locked"],fetch,repo,timeout=300)
    phase = "frozen_reference_build"
    rows = helper.command(["cargo","build","--frozen","--lib","-p","headroom-core",
                           "--target-dir",str(target),"--message-format=json-render-diagnostics"],
                          env,repo,timeout=480)
    helper.locked(repo/"Cargo.lock",LOCK)
    helper.command(["git","diff","--no-ext-diff","--quiet","HEAD","--"],env,repo)
    return target,rows

def link(work, name, env, repo, target, raw):
    rows = [json.loads(line) for line in raw.splitlines()]
    check(rows[-1]=={"reason":"build-finished","success":True})
    artifacts = [r for r in rows if r["reason"]=="compiler-artifact"]
    row, = [r for r in artifacts if r["target"]["name"]=="headroom_core"]
    source = repo/"crates/headroom-core"
    check(row["manifest_path"]==str(source/"Cargo.toml") and
          row["target"]["src_path"]==str(source/"src/lib.rs") and
          row["target"]["kind"]==["lib"] and not row["profile"]["test"] and not row["fresh"])
    check(row["features"]==([] if name=="product" else ["default","ml"]))
    seg, = [r for r in artifacts if r["target"]["name"]=="icu_segmenter"]
    wanted = {"compiled_data"} if name=="product" else {"compiled_data","default","auto","lstm"}
    check(set(seg["features"])==wanted)
    print(name,"core features:",row["features"],"ICU features:",sorted(wanted),flush=True)
    paths = set()
    for entry in artifacts:
        for file in map(Path,entry["filenames"]):
            if file.suffix in {".rlib",".so"}:
                check(file.is_relative_to(target) and file.resolve(strict=True)==file)
                paths.add(file.parent)
    library = target/"debug/libheadroom_core.rlib"
    check(str(library) in row["filenames"] and len(paths)>0)
    program = CI/"dense_046.rs"
    check(helper.digest(helper.read(program))==DRIVER)
    exe = work/name
    args = ["rustc","--edition=2021",str(program),"--extern","headroom_core="+str(library),
            "-o",str(exe),*(f"-Ldependency={p}" for p in sorted(paths))]
    helper.command(args,env,work,timeout=120)
    result = helper.read(exe,80*1024**2)
    check(result.startswith(b"\x7fELF"))
    with library.open("rb") as f:
        digest = hashlib.file_digest(f,"sha256").hexdigest()
    print(name,"raw rlib:",digest,"driver:",helper.digest(result),flush=True)
    return result

def isolated(work, env, image, args, payload, timeout, limit):
    # The client writes to capped regular files. Clean up only our own daemon
    # object on timeout, after checking its exact full ID, nonce and image.
    import resource, uuid
    check(work.resolve(strict=True)==work and re.fullmatch("sha256:[a-f0-9]{64}",image))
    name = "dense-"+uuid.uuid4().hex
    cidfile = work/(name+".cid")
    check(not cidfile.exists() and not cidfile.is_symlink())
    def cap():
        resource.setrlimit(resource.RLIMIT_FSIZE,(limit,limit))
    complete = False
    try:
        with tempfile.TemporaryFile(dir=work) as out, tempfile.TemporaryFile(dir=work) as err:
            result = subprocess.run(["docker","run","--name",name,"--cidfile",str(cidfile),
                                     "--rm","-i","--pull=never","--network=none","--read-only",
                                     "--user=65534:65534","--cap-drop=ALL","--security-opt=no-new-privileges",
                                     "--memory=512m","--memory-swap=512m","--cpus=2",*args],
                                    input=payload,stdout=out,stderr=err,preexec_fn=cap,
                                    env=env,cwd=work,timeout=timeout)
            complete = result.returncode==0
            out.seek(0)
            err.seek(0)
            result.stdout,result.stderr = out.read(limit+1),err.read(limit+1)
            check(len(result.stdout)<=limit and len(result.stderr)<=limit)
            return result
    finally:
        if not complete:
            def inspect(identity):
                response = subprocess.run(["docker","container","inspect","--format",
                    "{{.Id}} {{.Name}} {{.Image}}",identity],env=env,capture_output=True,timeout=10)
                return response.stdout.decode().split() if response.returncode==0 else []
            current = inspect(name)
            if current:
                cid,alias,source = current
                check(re.fullmatch("[a-f0-9]{64}",cid) and alias=="/"+name and source==image)
                if cidfile.exists():
                    check(cidfile.resolve(strict=True)==cidfile and cidfile.read_text().strip()==cid)
                removed = subprocess.run(["docker","container","rm","--force",cid],
                                         env=env,capture_output=True,timeout=10)
                check(removed.returncode==0 or not inspect(cid))

def runtime(work, binaries, payload):
    env = {"HOME":str(work/"home"),"PATH":"/usr/bin:/bin","LANG":"C"}
    files = {"bin/"+name:binary for name,binary in binaries.items()}
    for name in ("libc.so.6","libgcc_s.so.1","libm.so.6","ld-linux-x86-64.so.2"):
        host = Path("/usr/lib/x86_64-linux-gnu")/name
        check(host.stat().st_uid==0 and not host.stat().st_mode & 0o022)
        dest = "lib64/" if name.startswith("ld-") else "lib/x86_64-linux-gnu/"
        files[dest+name] = helper.read(host)
    tarpath = work/"raw.tar"
    with tarfile.open(tarpath,"x") as tar:
        for name,data in sorted(files.items()):
            info = tarfile.TarInfo(name)
            info.size,info.mode = len(data),0o555
            tar.addfile(info,io.BytesIO(data))
    with tarpath.open("rb") as src:
        image = helper.command(["docker","image","import","-"],env,work,stdin=src).decode().strip()
    check(re.fullmatch("sha256:[a-f0-9]{64}",image))
    def execute(name):
        run = isolated(work,env,image,["--pids-limit=32",image,"/bin/"+name],payload,120,4*1024**2)
        check(run.returncode==0 and not run.stderr and len(run.stdout)<=4*1024**2)
        return run.stdout
    return execute("oracle"),execute("product")

def unpack(raw):
    parts = raw.split(b"\0")
    check(len(parts)==7*1054+1 and not parts[-1])
    out = []
    for i in range(1054):
        index,body,before,after,ratio,kept,total = parts[i*7:i*7+7]
        check(index==str(i).encode() and re.fullmatch(b"[0-9a-f]{16}",ratio))
        check(all(re.fullmatch(b"0|[1-9][0-9]{0,6}",p) for p in (before,after,kept,total)))
        check(int(kept)<=int(total) and len(body)<=262144)
        body.decode("utf-8")
        out.append((body,before,after,ratio,kept,total))
    return out

def exact(c):
    check(set(c)==set(FIELDS) and type(c["compressed"]) is str and type(c["compression_ratio"]) is float)
    def field(k):
        if k=="compressed":
            return c[k].encode()
        if k=="compression_ratio":
            return struct.pack(">d",c[k]).hex().encode()
        check(type(c[k]) is int)
        return str(c[k]).encode()
    return tuple(field(k) for k in FIELDS)

def compare(records, expected, measured):
    counters = {k:[0,0] for k in (*GROUPS,"http")}
    mismatches = Counter()
    for (groups,name,req,capture),oracle,product in zip(records,unpack(expected),unpack(measured),strict=True):
        if groups==("controls",):
            original = req["content"]
            count = len(original.split())
            check(product==exact(dict(compressed=original,original_tokens=count,compressed_tokens=count,
                                      compression_ratio=1.0,kept_segments=0,total_segments=0)))
            print("Refusal control:",name,"original preserved; differs from official:",oracle!=product)
            continue
        if groups==("http",):
            check(oracle[0]==capture.encode())
        elif capture is not None:
            check(oracle==exact(capture))
        for group in groups:
            counters[group][0] += oracle[0]==product[0]
            counters[group][1] += oracle==product
        for field,a,b in zip(FIELDS,oracle,product,strict=True):
            if a!=b:
                mismatches[field] += 1
    for group,count in (GROUPS|{"http":3}).items():
        body,all_fields = counters[group]
        print("Default raw:",group,"body:",body,"six fields:",all_fields,"of",count)
    print("Differing raw fields:",dict(mismatches),flush=True)
    check(not mismatches)
    print("Exact upstream gate: 1046 distinct raw requests; 229 bodies; 950 effective requests; "
          "one overlapping release fixture. HTTP samples and refusal controls counted separately.")

def main():
    global phase
    check(sys.flags.isolated and sys.flags.no_site and __debug__ and len(sys.argv)==6)
    release = sys.argv[1]
    scratch,product,reference = map(Path,sys.argv[2:5])
    check(scratch.resolve(strict=True)==scratch and not scratch.is_relative_to(ROOT))
    path = CI/"verify_icu046.py"
    code = path.read_bytes()
    check(path.resolve(strict=True)==path and hashlib.sha256(code).hexdigest()==
          "5427c3d54e26c7dce8441bb7207a93c1ba408cf284b2f82da2704038e53a128b")
    exec(compile(code,str(path),"exec"),helper.__dict__)
    helper.locked(ROOT/"Cargo.lock",CANDIDATE)
    bridge, = scratch.glob("text-bridge.????????")
    check(bridge.resolve(strict=True)==bridge)
    def receipt():
        raw = helper.read(bridge/"route-image")
        check(helper.digest(raw)==sys.argv[5])
        image,cli,core,stream,*probes = raw.decode().splitlines()
        check(re.fullmatch("sha256:[a-f0-9]{64}",image))
        check(helper.digest(helper.read(bridge/"main.jsonl"))==stream)
        for path,pin in zip((scratch/"headroom-ci/headroom",bridge/"main/debug/libheadroom_core.rlib",
                             bridge/"native-bridge",bridge/"projected-bridge"),[cli,core,*probes],strict=True):
            check(path.resolve(strict=True)==path and path.stat().st_size<=128*1024**2)
            with path.open("rb") as f:
                check(hashlib.file_digest(f,"sha256").hexdigest()==pin)
    receipt()
    with tempfile.TemporaryDirectory(dir=scratch,prefix="dense-raw.") as folder:
        work = Path(folder)
        (work/"home").mkdir()
        (work/"cargo-home").mkdir()
        candidate = helper.tools(scratch/"dense-work",release,product)
        env = helper.tools(work,"1.100.1",reference)|{
            "GIT_TERMINAL_PROMPT":"0","GIT_CONFIG_GLOBAL":"/dev/null","GIT_CONFIG_NOSYSTEM":"1"}
        repo = source(work,env)
        phase = "inputs"
        records,payload = corpus(repo)
        print("Corpus:",CORPUS,"including 6 release captures; bounded driver payload:",len(payload),flush=True)
        target,stream = build(work,repo,env)
        phase = "link_reference"
        oracle = link(work,"oracle",env,repo,target,stream)
        phase = "link_product"
        binary = link(work,"product",candidate,ROOT,bridge/"main",helper.read(bridge/"main.jsonl"))
        check(binary!=oracle)
        phase = "isolated_runtime"
        outputs = runtime(work,{"oracle":oracle,"product":binary},payload)
        phase = "final_pins"
        receipt()
        check(corpus(repo)==(records,payload) and helper.digest(helper.read(CI/"dense_046.rs"))==DRIVER)
        helper.locked(ROOT/"Cargo.lock",CANDIDATE)
        helper.locked(repo/"Cargo.lock",LOCK)
        phase = "exact_comparison"
        compare(records,*outputs)

if __name__=="__main__":
    try:
        main()
    except (Exception,SystemExit):
        print("Dense raw comparison stopped at",phase)
        sys.exit(2)
