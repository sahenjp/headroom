"""Build a disposable, allowlisted MCP client image without installing SDK code on the runner."""
from pathlib import Path
from hashlib import md5, sha256
import tempfile
import importlib.util, io, re, runpy, subprocess, sys, tarfile

FILES = {
    "mcp_sdk_230.lock": "a580309075b69225abe6ce479096440f11e099ae68b63a7ec80b5d8030d85bd2",
    "verify_mcp_sdk_230.py": "4f11dd904fa80133e53f2091ef116f6e89a33a165d3efa08843bd4350d854fd9",
    "check_mcp_sdk_230.py": "d6366c03c1a395ec296470d1f084f60967e327af1535bc03cab147f1c7eee133",
    "prepare_mcp_sdk_230.py": "c00e514dd3dd3fd3c8b01663a7fe0891191c3b59f1e87a9632f33635d2280d03",
}
CLI = "e1e2f082b92106ae92037d42279b0a0ad18ccc8cc56797902239e9055084e663"
TREE = "7c4cc47968be0899e09c9b29914c6e859592b80b"
HELPER = "213e65448b5886a70865a96b10c6a911202fce973c20b1bc99df7a27c4a05179"
stage = "pins"
preparer = None
def require(ok):
    if not ok:
        raise ValueError()
def pinned(path,h):
    require(path.resolve(strict=True) == path and path.is_file() and sha256(path.read_bytes()).hexdigest()==h)

def inspect_elf(path, env):
    # Parse dynamic entries only. Never load a wheel extension on the runner.
    result = subprocess.run(["/usr/bin/readelf","-dW",str(path)],env=env,capture_output=True,
                            text=True,timeout=8,check=True)
    text = result.stdout
    require(not result.stderr and len(text) <= 32768)
    require(not re.search(r"\((RPATH|RUNPATH|FILTER|AUXILIARY|AUDIT|DEPAUDIT)\)",text))
    deps = re.findall(r"\(NEEDED\)[^\n]*\[([A-Za-z0-9_.+-]+)\]",text)
    require(0 < len(set(deps)) == len(deps) == text.count("(NEEDED)"))
    return set(deps), re.findall(r"\(SONAME\)[^\n]*\[([A-Za-z0-9_.+-]+)\]",text)

def wheel_closure(work, tree, files, env):
    global stage
    stage = "wheel_elf"
    base = {"libc.so.6","libgcc_s.so.1","ld-linux-x86-64.so.2"}
    compat = {"librt.so.1","libpthread.so.0","libdl.so.2"}
    allowed = base | compat | {"libm.so.6"}
    pyd = "pydantic_core/_pydantic_core.cpython-312-x86_64-linux-gnu.so"
    rpds = "rpds/rpds.cpython-312-x86_64-linux-gnu.so"
    known = {
        pyd: ("b1fc1ac97456fe84e3ef939099c6a6a622a23e5fbf77a439c96390a9774f725b",base | compat),
        rpds: ("627491614eecdb6d41f8d569d20e60545d4b3c5cd59e4ccadc275a940df73336",base | {"libpthread.so.0"}),
    }
    # All bytes were already checked against the pinned wheel SHA-256 and its RECORD.
    extensions = {p for p,b in tree.items() if b.startswith(b"\x7fELF") or p.endswith(".so")}
    require(extensions == {pyd,rpds,"_cffi_backend.cpython-312-x86_64-linux-gnu.so",
                           "cryptography/hazmat/bindings/_rust.abi3.so"})
    needs = set()
    with tempfile.TemporaryDirectory(dir=work) as scratch:
        for index,key in enumerate(sorted(extensions)):
            data = tree[key]
            require(data.startswith(b"\x7fELF") and len(data) <= 32 * 1024**2)
            probe = Path(scratch) / str(index)
            with probe.open("xb") as fp:
                fp.write(data)
            probe.chmod(0o400)
            pinned(probe,sha256(data).hexdigest())
            deps, _ = inspect_elf(probe,env)
            require(deps <= allowed)
            if key in known:
                digest, expected = known[key]
                require(sha256(data).hexdigest() == digest and deps == expected)
            needs.update(deps)
    def present(name):
        roots = ("lib/x86_64-linux-gnu/","usr/lib/x86_64-linux-gnu/")
        if name == "ld-linux-x86-64.so.2":
            roots += ("lib64/","usr/lib64/")
        return any(prefix+name in files for prefix in roots)
    missing = {name for name in needs if not present(name)}
    require(missing <= compat)
    print("SDK wheel ELF:",len(extensions),"needed:",len(needs),"absent:",len(missing),flush=True)
    if not missing:
        return {}
    stage = "libc_provenance"
    def package(*args):
        return subprocess.run(["/usr/bin/dpkg-query",*args],env=env,timeout=8,text=True,
                              capture_output=True,check=True).stdout
    require(package("-W","-f=${Status}","libc6:amd64") == "install ok installed")
    inventory = package("--control-show","libc6:amd64","md5sums").splitlines()
    added = {}
    for name in sorted(missing):
        dest = "lib/x86_64-linux-gnu/" + name
        host = Path("/usr") / dest
        require(host.resolve(strict=True)==host and host.is_file())
        stat = host.stat()
        require(stat.st_uid == 0 and not stat.st_mode & 0o022 and 0 < stat.st_size < 1024**2)
        # The installed package's inventory checksum is an extra consistency check.
        checksum, = [line.split("  ",1)[0] for line in inventory
                     if line.endswith(("  "+dest,"  usr/"+dest))]
        data = host.read_bytes()
        require(md5(data,usedforsecurity=False).hexdigest()==checksum)
        require(inspect_elf(host,env) == ({"libc.so.6"},[name]))
        require(not present(name) and dest not in files)
        files[dest] = host
        added[dest] = sha256(data).hexdigest()
        print("SDK libc6 compatibility object:",name,flush=True)
    require(all(present(name) for name in needs))
    return added

def main():
    global stage, preparer
    require(len(sys.argv)==5 and sys.flags.isolated and sys.flags.no_site and sys.version_info[:2]==(3,12))
    project = Path.cwd()
    root = project / ".github/ci"
    work, uv = map(Path,sys.argv[1:3])
    trial, fingerprint = sys.argv[3:]
    require(work.resolve(strict=True) == work and work.is_dir() and re.fullmatch("[0-9a-f]{40}",trial))
    require(re.fullmatch("[0-9a-f]{64}",fingerprint))
    for filename, value in FILES.items():
        pinned(root / filename, value)
    helper = work.parent / "verify_bedrock_trial.py"
    pinned(helper, HELPER)
    client = work.parent / "headroom-ci/headroom"
    identity = client.parent / "fingerprint.txt"
    pinned(identity,fingerprint)
    pinned(client,CLI)
    require(identity.read_text(encoding="ascii").splitlines() == [
        "commit="+trial,"source_tree="+TREE,"rust=1.100.1",
        "compiler=20ddd01716a87c0fcf06ae4752d85a4abc15bcdf",
        "lock_sha256=85fe8ed50e9f6c77f7439e1144a82298ff51e8017c4d3d66d197daf938600251",
        CLI+"  headroom","fd55a6eb459eaab52cfdcb05991ae355c6ba9fa8a1d97dba610e397e8297378e  headroom-proxy"])
    stage = "verify"
    # No site initialization or path hooks. Use an existing runner metadata parser only.
    for base in ("/usr/lib/python3/dist-packages","/usr/local/lib/python3.12/dist-packages"):
        if Path(base,"packaging","__init__.py").is_file():
            sys.path.append(base)
            break
    else:
        raise ValueError("missing host parser")
    spec = importlib.util.spec_from_file_location("wheel_inputs", root/"prepare_mcp_sdk_230.py")
    preparer = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(preparer)
    tree = preparer.verify(preparer.inputs(uv),work/"wheels")
    require(len(tree) > 28)
    print("Verified 28 wheel records, compatible tags and 48 dependency edges.", flush=True)
    stage = "pack"
    shared = runpy.run_path(str(helper))
    env = {"HOME":str(work),"LANG":"C","PATH":"/usr/bin:/bin"}
    inputs = {}
    python = str(shared["python_inputs"](project,inputs,env))
    require(python == "/usr/bin/python3.12")
    files = {k:v for k,v in inputs.items() if k.startswith(("usr/","lib/","lib64/"))}
    shared["collect"](client, "bin/headroom", files, env)
    additions = wheel_closure(work,tree,files,env)
    stage = "pack"
    files["checks/mcp_sdk_230.lock"] = root/"mcp_sdk_230.lock"
    files["checks/trial.py"] = root/"verify_mcp_sdk_230.py"
    archive = work/"runtime.tar"
    with tarfile.open(archive,"x",dereference=True) as tar:
        tmp = tarfile.TarInfo("tmp")
        tmp.type = tarfile.DIRTYPE
        tmp.mode = 0o1777
        tar.addfile(tmp)
        for name, path in sorted(files.items()):
            require(path.resolve(strict=True)==path and path.is_file())
            info = tar.gettarinfo(str(path),arcname=name)
            require(info.isreg() and not name.startswith("/") and ".." not in Path(name).parts)
            info.uid = info.gid = info.mtime = 0
            info.uname = info.gname = ""
            info.mode = 0o555
            if name in additions:
                data = path.read_bytes()
                require(sha256(data).hexdigest() == additions[name] and len(data) == info.size)
                tar.addfile(info,io.BytesIO(data))
            else:
                with path.open("rb") as fp:
                    tar.addfile(info,fp)
        for name,data in sorted(tree.items()):
            info = tarfile.TarInfo("sdk/"+name)
            info.mode = 0o444
            info.size = len(data)
            tar.addfile(info,io.BytesIO(data))
    pinned(client,CLI)
    for filename, value in FILES.items():
        pinned(root / filename, value)
    with archive.open("rb") as fp:
        image = subprocess.check_output(["docker","image","import","-"],env=env,stdin=fp,
                                        stderr=subprocess.DEVNULL,timeout=90,text=True).strip()
    require(re.fullmatch(r"sha256:[0-9a-f]{64}",image))
    stage = "isolated_runtime"
    result = subprocess.run([
        "docker","run","--rm","--pull=never","--network=none","--read-only",
        "--user=65534:65534","--cap-drop=ALL","--security-opt=no-new-privileges",
        "--pids-limit=128","--memory=1g","--cpus=2","--tmpfs=/tmp:rw,nosuid,nodev,noexec,mode=1777,size=128m",
        "-w","/tmp","-e","HOME=/tmp","-e","PATH=/usr/bin:/bin","-e","LANG=C.UTF-8",
        "-e","AWS_EC2_METADATA_DISABLED=true","-e","HEADROOM_OFFLINE=1","-e","HF_HUB_OFFLINE=1",
        "-e","DO_NOT_TRACK=1",image,python,"-IBS","/checks/trial.py"
    ], env=env,capture_output=True,timeout=250)
    require(len(result.stdout)<=8192)
    stage = "safe_result"
    check = root / "check_mcp_sdk_230.py"
    pinned(check,FILES[check.name])
    validated = subprocess.run([python,"-IBS",str(check)],env=env,input=result.stdout,
                               capture_output=True,timeout=10)
    require(len(validated.stdout)<2048 and not validated.stderr)
    print(validated.stdout.decode("ascii").strip(), flush=True)
    require(result.returncode==0 and validated.returncode==0)
    pinned(client,CLI)
    print("Synthetic MCP SDK transport subset only. No editor, cloud or full release comparison.")

if __name__ == "__main__":
    try:
        main()
    except (Exception, SystemExit):
        print("MCP transport trial failed at",preparer.phase if stage == "verify" and hasattr(preparer,"phase") else stage)
        sys.exit(2)
