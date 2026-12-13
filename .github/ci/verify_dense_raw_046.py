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
CANDIDATE = "85fe8ed50e9f6c77f7439e1144a82298ff51e8017c4d3d66d197daf938600251"
CORPUS = "ba9c90d60102beb1e84b50468f28e4b6bd94cb3788fe78fd10428fbb8b710c61"
DRIVER = "049c54afec9bacf9947fea7d99c9d3601488dc35eb47531653fdcaee65de8e25"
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

LIBS = ("libc.so.6","libgcc_s.so.1","libm.so.6","ld-linux-x86-64.so.2")
CXX = "libstdc++.so.6"
KNOWN = {*LIBS,CXX,"libpthread.so.0","libdl.so.2","librt.so.1",
         "libz.so.1","libcrypto.so.3","libssl.so.3","libsqlite3.so.0","libonnxruntime.so"}
LOADER = "/lib64/ld-linux-x86-64.so.2"

def elf(path, contents, label, env, driver):
    check(path.resolve(strict=True)==path and path.is_file() and not path.is_symlink())
    check(path.stat().st_size==len(contents) and contents.startswith(b"\x7fELF"))
    stdout = helper.command(["/usr/bin/readelf","-W","-h","-d","-l",str(path)],env,path.parent,timeout=15)
    check(len(stdout)<128*1024 and helper.read(path,80*1024**2)==contents)
    data = stdout.decode("ascii")
    check(re.search(r"Class:\s+ELF64",data) and re.search(r"Machine:\s+Advanced Micro Devices X86-64",data))
    interpreter = re.findall(r"\[Requesting program interpreter: ([^]]+)\]",data)
    names = re.findall(r"\(NEEDED\)\s+Shared library: \[([^]]+)\]",data)
    check(len(names)==data.count("(NEEDED)")==len(set(names)))
    ok = interpreter==[LOADER] or (not driver and not interpreter)
    paths = sum(data.count("("+tag+")") for tag in ("RPATH","RUNPATH","AUDIT","DEPAUDIT","FILTER","AUXILIARY"))
    missing = set(names)-set(LIBS)
    print("ELF:",label,"size:",len(contents),"interpreter valid:",ok,"special paths:",paths,
          "needed:",sorted(set(names)&KNOWN),"unknown:",len(set(names)-KNOWN),
          "absent:",len(missing),flush=True)
    if driver:
        expected = set(LIBS)|({CXX} if label=="oracle" else set())
        return ok and not paths and set(names)==expected
    if label==CXX:
        soname = re.findall(r"\(SONAME\)\s+Library soname: \[([^]]+)\]",data)
        check(not interpreter and soname==[CXX] and data.count("(SONAME)")==1)
        check({"libc.so.6","libm.so.6","libgcc_s.so.1"}<=set(names))
    return ok and not paths and not missing

def diagnosis(code, stdout, stderr, cap):
    panic = re.fullmatch(rb"probe-panic ([0-9]{1,4})\n",stderr)
    if panic and int(panic[1])<=1054:
        return "panic-index-"+str(int(panic[1]))
    if max(len(stdout),len(stderr))>=cap:
        return "output-cap"
    if b"error while loading shared libraries" in stderr:
        return "loader"
    if code in (125,126,127):
        return "launch"
    if code:
        return "nonzero"
    if stderr:
        return "stderr"
    return "clean"

def raw_run(work,env,image,name,single,payload,limit):
    # Inspect only our private, unstarted container before attaching any input.
    # Keep its verified full ID for removal even when later inspection fails.
    global phase
    import resource, signal, uuid
    check(name in ("product","oracle") and re.fullmatch("sha256:[a-f0-9]{64}",image))
    check(work.resolve(strict=True)==work and 0<len(payload)<=2*1024**2)
    part = ("smoke_" if single else "aggregate_")+name
    nonce = "dense-"+uuid.uuid4().hex
    argv = ["/bin/"+name]+(["--smoke"] if single else [])
    def control(*args,seconds=6):
        return subprocess.run(["docker","container",*args],env=env,cwd=work,
                              stdin=subprocess.DEVNULL,capture_output=True,timeout=seconds)
    def info(identity,*fields):
        fmt = "\n".join("{{json ."+field+"}}" for field in fields)
        r = control("inspect","--format",fmt,identity)
        check(r.returncode==0 and not r.stderr and len(r.stdout)<8192)
        values = [json.loads(line) for line in r.stdout.splitlines()]
        check(len(values)==len(fields))
        return values
    def recover():
        # Retry discovery by this nonce only, including on a create timeout.
        for _ in range(2):
            try:
                key,alias,source = info(nonce,"Id","Name","Image")
                check(re.fullmatch("[0-9a-f]{64}",key) and alias=="/"+nonce and source==image)
                return key
            except (ValueError,TypeError,OSError,subprocess.TimeoutExpired):
                continue
        raise ValueError("identity unavailable")
    def remove(key):
        for _ in range(2):
            try:
                control("rm","--force",key)
                left = control("ls","-aq","--no-trunc","--filter","id="+key)
                if left.returncode==0 and not left.stderr and not left.stdout.strip():
                    return
            except (OSError,subprocess.TimeoutExpired):
                continue
        raise ValueError("cleanup unavailable")
    def interrupt(*_):
        raise TimeoutError()
    def cap():
        resource.setrlimit(resource.RLIMIT_FSIZE,(limit,limit))
    cid = None
    code = None
    previous = signal.signal(signal.SIGTERM,interrupt)
    try:
        phase = part+"_create"
        created = control("create","--name",nonce,"-i","--pull=never","--network=none",
                          "--read-only","--user=65534:65534","--cap-drop=ALL",
                          "--security-opt=no-new-privileges","--log-driver=none",
                          "--pids-limit=32","--memory=512m","--memory-swap=512m","--cpus=2",
                          image,*argv,seconds=20)
        phase = part+"_identity"
        cid = recover()
        check(created.returncode==0 and not created.stderr and created.stdout.strip()==cid.encode())
        phase = part+"_restrictions"
        fields = ("State.Status","Config.Cmd","Config.User","Config.OpenStdin","Config.Tty",
                  "HostConfig.NetworkMode","HostConfig.ReadonlyRootfs","HostConfig.Privileged",
                  "HostConfig.PidsLimit","HostConfig.Memory","HostConfig.MemorySwap",
                  "HostConfig.NanoCpus","HostConfig.LogConfig.Type","HostConfig.AutoRemove",
                  "HostConfig.CapDrop","HostConfig.CapAdd","HostConfig.SecurityOpt","Mounts")
        measured = info(cid,*fields)
        check(measured[:15]==["created",argv,"65534:65534",True,False,"none",True,False,32,
                              512*1024**2,512*1024**2,2000000000,"none",False,["ALL"]])
        check(measured[15] in (None,[]) and measured[16]==["no-new-privileges"] and measured[17] in (None,[]))
        phase = part+"_start"
        with tempfile.TemporaryFile(dir=work) as out, tempfile.TemporaryFile(dir=work) as err:
            result = subprocess.run(["docker","container","start","-ai",cid],env=env,cwd=work,
                                    input=payload,stdout=out,stderr=err,preexec_fn=cap,
                                    timeout=20 if single else 120)
            code = result.returncode
            out.seek(0)
            err.seek(0)
            result.stdout,result.stderr = out.read(limit+1),err.read(limit+1)
            print("Raw process:",part,"exit:",code,"category:",diagnosis(code,result.stdout,result.stderr,limit),
                  "stdout bytes:",len(result.stdout),"stderr bytes:",len(result.stderr),flush=True)
            return result
    finally:
        checkpoint = phase
        try:
            if cid is None:
                phase = part+"_recover"
                cid = recover()
            try:
                phase = part+"_state"
                state,oom,exitcode = info(cid,"State.Status","State.OOMKilled","State.ExitCode")
                check(type(oom) is bool and type(exitcode) is int)
                print("Raw state:",part,"exited:",state=="exited","OOM:",oom,"exit:",exitcode,flush=True)
                if code is not None:
                    check(state=="exited" and not oom and code==exitcode)
            finally:
                phase = part+"_cleanup"
                remove(cid)
                phase = checkpoint if code is None else part+"_state"
        finally:
            signal.signal(signal.SIGTERM,previous)

def smoke_check(records,payload):
    i, = [i for i,row in enumerate(records) if row[1]=="unicode_d46b3fb761b1"]
    fields = payload.split(b"\0")
    check(len(fields)==1054*3+1 and not fields[-1])
    request = b"\0".join(fields[i*3:i*3+3])+b"\0"
    expected = b"0\0"+b"\0".join(exact(records[i][3]))+b"\0"
    check(len(request)==711 and helper.digest(request)=="dc5b6c5e7a31bdd2390b89cb1e94a7be7a7bdbacb22bee24848b8b0edc45cc3a")
    check(len(expected)==325 and helper.digest(expected)=="a73cb99881e43fd8bf436551a557ca59adb1c4ef3085859d147e9830ce8e6e24")
    return request,expected

def cpp_runtime(env):
    # Only the official driver requires this SONAME. The runner supplies the
    # installed package; never fetch, execute or search for another library.
    base = Path("/usr/lib/x86_64-linux-gnu")
    for parent in (base,base.parent,base.parent.parent):
        check(parent.resolve(strict=True)==parent and parent.is_dir())
        check(parent.stat().st_uid==0 and not parent.stat().st_mode & 0o022)
    link = base/CXX
    check(link.is_symlink() and link.lstat().st_uid==0)
    version = link.readlink()
    check(re.fullmatch(r"libstdc\+\+\.so\.6\.0\.[0-9]{1,3}",str(version)))
    real = base/version
    check(link.resolve(strict=True)==real and real.resolve(strict=True)==real and real.is_file())
    check(real.stat().st_uid==0 and not real.stat().st_mode & 0o022)
    package = "libstdc++6:amd64"
    def query(*args):
        status = subprocess.run(["/usr/bin/dpkg-query",*args],env=env,stdin=subprocess.DEVNULL,
                                capture_output=True,timeout=8,check=True)
        check(not status.stderr and len(status.stdout)<128*1024)
        return status.stdout.decode("ascii")
    check(query("-W","-f=${Status} ${Architecture}",package)=="install ok installed amd64")
    owned = query("--listfiles",package).splitlines()
    check(owned.count(str(link))==owned.count(str(real))==1)
    checksums = query("--control-show",package,"md5sums").splitlines()
    checksum, = [s.split("  ",1)[0] for s in checksums if s.endswith("  "+str(real.relative_to("/")))]
    data = helper.read(real,8*1024**2)
    check(hashlib.md5(data,usedforsecurity=False).hexdigest()==checksum)
    check(elf(real,data,CXX,env,False))
    check(link.resolve(strict=True)==real and link.lstat().st_uid==0)
    print("Closed oracle dependency:",CXX,"package:",package,"SHA256:",helper.digest(data),flush=True)
    return data

def runtime(work, binaries, payload, records):
    global phase
    phase = "smoke_fixture"
    smoke,expected = smoke_check(records,payload)
    env = {"HOME":str(work/"home"),"PATH":"/usr/bin:/bin","LANG":"C"}
    phase = "elf_drivers"
    check(set(binaries)=={"oracle","product"})
    approved = [elf(work/name,data,name,env,True) for name,data in binaries.items()]
    files = {"bin/"+name:binary for name,binary in binaries.items()}
    for name in LIBS:
        phase = "host_"+name
        host = Path("/usr/lib/x86_64-linux-gnu")/name
        check(host.stat().st_uid==0 and not host.stat().st_mode & 0o022)
        dest = "lib64/" if name.startswith("ld-") else "lib/x86_64-linux-gnu/"
        files[dest+name] = helper.read(host)
        approved.append(elf(host,files[dest+name],name,env,False))
    phase = "elf_closure"
    check(len(approved)==6 and all(approved))
    phase = "oracle_cpp_runtime"
    files["lib/x86_64-linux-gnu/"+CXX] = cpp_runtime(env)
    phase = "capsule"
    tarpath = work/"raw.tar"
    with tarfile.open(tarpath,"x") as tar:
        for name,data in sorted(files.items()):
            info = tarfile.TarInfo(name)
            info.size,info.mode = len(data),0o555
            tar.addfile(info,io.BytesIO(data))
    with tarfile.open(tarpath,"r:") as tar:
        check(tar.getnames()==sorted(files))
        for member in tar.getmembers():
            check(member.isfile() and member.mode==0o555 and member.size==len(files[member.name]))
            check(tar.extractfile(member).read()==files[member.name])
    phase = "image_import"
    with tarpath.open("rb") as src:
        image = helper.command(["docker","image","import","-"],env,work,stdin=src).decode().strip()
    check(re.fullmatch("sha256:[a-f0-9]{64}",image))
    def execute(name, single):
        global phase
        phase = ("smoke_" if single else "aggregate_")+name
        limit = 65536 if single else 4*1024**2
        run = raw_run(work,env,image,name,single,smoke if single else payload,limit)
        phase = ("smoke_" if single else "aggregate_")+name+"_output"
        check(run.returncode==0 and not run.stderr and len(run.stdout)<limit)
        phase += "_protocol"
        if single:
            check(run.stdout==expected)
            print("Exact release smoke:",name,"unicode_d46b3fb761b1 six fields",flush=True)
        else:
            check(len(unpack(run.stdout))==1054)
        return run.stdout
    for name in ("oracle","product"):
        execute(name,True)
    return execute("oracle",False),execute("product",False)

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
        outputs = runtime(work,{"oracle":oracle,"product":binary},payload,records)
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
    except subprocess.TimeoutExpired:
        print("Dense raw timeout at",phase)
        sys.exit(2)
    except (Exception,SystemExit):
        print("Dense raw comparison stopped at",phase)
        sys.exit(2)
