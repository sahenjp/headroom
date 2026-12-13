"""Build a disposable, allowlisted MCP client image without installing SDK code on the runner."""
from pathlib import Path
from hashlib import sha256
import importlib.util, io, re, runpy, subprocess, sys, tarfile

FILES = {
    "mcp_sdk_230.lock": "a580309075b69225abe6ce479096440f11e099ae68b63a7ec80b5d8030d85bd2",
    "verify_mcp_sdk_230.py": "ae4e78ebd48273118d714f7add2040e004077b7bd1a9abe8da34b98b43b74495",
    "check_mcp_sdk_230.py": "12098bfbfac5c5c22a51c620e562854bfe3a55be218684555a83881eac386536",
    "prepare_mcp_sdk_230.py": "c00e514dd3dd3fd3c8b01663a7fe0891191c3b59f1e87a9632f33635d2280d03",
}
CLI = "db0dfa36b8f424325e35dc4b35a5056c044654f9a681ac6a31b2330c53c0ce10"
TREE = "9df65108e1d2cc93328747d15ec927c45e8e480c"
HELPER = "70a6f6306de410fb9150bded1234c7ac9565d0414dab69715accae4ce645131a"
stage = "pins"
preparer = None
def require(ok):
    if not ok:
        raise ValueError()
def pinned(path,h):
    require(path.resolve(strict=True) == path and path.is_file() and sha256(path.read_bytes()).hexdigest()==h)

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
        "lock_sha256=4b26536ee23f66e57cca18ddd41036b0b2bd47895e59c75761f7992a843dded0",
        CLI+"  headroom","35a0ff9537c6b6965e0b904a3fa1d58ee7e471a9b0c5f5fc59bb03bcd3b09b61  headroom-proxy"])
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
