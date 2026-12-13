"""CI setup: verify a narrow, locked PyPI wheel slice, never install or import its packages."""
from email.parser import BytesParser
from hashlib import sha256
from pathlib import Path, PurePosixPath
import base64, csv, io, json, os, re, stat, sys, tomllib
from urllib.request import build_opener, HTTPRedirectHandler, ProxyHandler, Request
from zipfile import ZipFile

LOCK = Path(".github/ci/mcp_sdk_230.lock")
LOCK_SHA = "a580309075b69225abe6ce479096440f11e099ae68b63a7ec80b5d8030d85bd2"
UV_SHA = "362b07b090a215b7bd2fa81d34d254492f8d2849a8b7852b4405a8d7f9196804"
TOTAL = 9488180
phase = "setup"

def require(ok):
    if not ok:
        raise ValueError("invalid input")

class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        raise ValueError("redirect")

def fetch(url, cap):
    opener = build_opener(ProxyHandler({}), NoRedirect())
    req = Request(url, headers={"Accept-Encoding":"identity","User-Agent":"headroom-offline-sdk-test/1"})
    with opener.open(req, timeout=18) as response:
        require(response.geturl() == url and response.status == 200)
        data = response.read(cap + 1)
    require(len(data) <= cap)
    return data

def inputs(uv):
    require(sys.implementation.name == "cpython" and sys.version_info[:2] == (3,12))
    require(sys.platform == "linux" and os.uname().machine == "x86_64" and sys.flags.isolated)
    require(LOCK.is_file() and not LOCK.is_symlink() and sha256(LOCK.read_bytes()).hexdigest() == LOCK_SHA)
    require(uv.is_file() and not uv.is_symlink() and sha256(uv.read_bytes()).hexdigest() == UV_SHA)
    packages = tomllib.loads(uv.read_text(encoding="utf-8"))["package"]
    pins = {}
    for line in LOCK.read_text(encoding="ascii").splitlines():
        name, version, h = re.fullmatch(r"([a-z0-9-]+)==([0-9.]+) --hash=sha256:([a-f0-9]{64})",line).groups()
        p, = [p for p in packages if p["name"] == name and p["version"] == version]
        require(p["source"] == {"registry":"https://pypi.org/simple/"} and name not in pins)
        w, = [w for w in p["wheels"] if w["hash"] == "sha256:"+h]
        url = w["url"]
        match = re.fullmatch(r"https://files\.pythonhosted\.org/packages/([a-f0-9]{2})/([a-f0-9]{2})/"
                             r"([a-f0-9]{60})/([A-Za-z0-9_.+-]+\.whl)",url)
        require(match and type(w["size"]) is int and 0 < w["size"] <= 5_000_000)
        pins[name] = (version, h, url, match[4], w["size"], "".join(match.groups()[:3]))
    require(len(pins) == 28 and len({p[3] for p in pins.values()}) == 28)
    require(sum(p[4] for p in pins.values()) == TOTAL)
    return pins

def download(pins, out):
    global phase
    out.mkdir(mode=0o700)
    phase = "official_metadata"
    for name,(version,h,url,filename,size,b2) in pins.items():
        doc = json.loads(fetch(f"https://pypi.org/pypi/{name}/{version}/json", 4_000_000))
        require(doc["info"]["version"] == version and doc["info"]["yanked"] is False)
        item, = [r for r in doc["urls"] if r["filename"] == filename]
        require(item["url"] == url and item["digests"]["sha256"] == h and item["size"] == size
                and item["digests"]["blake2b_256"] == b2 and item["packagetype"] == "bdist_wheel"
                and item["yanked"] is False)
    phase = "wheel_hashes"
    for version,h,url,filename,size,b2 in pins.values():
        data = fetch(url,size)
        require(len(data) == size and sha256(data).hexdigest() == h)
        with (out / filename).open("xb") as dst:
            dst.write(data)
    print("Exact PyPI metadata and SHA-256 verified for 28 locked wheels; no installation.")

def payload(z, filename, name, version):
    from packaging.utils import canonicalize_name, parse_wheel_filename
    from packaging.tags import sys_tags
    from packaging.specifiers import SpecifierSet
    from packaging.version import Version
    from packaging.requirements import Requirement
    f_name, f_version, build, tags = parse_wheel_filename(filename)
    require(f_name == name and f_version == Version(version) and not build and tags.intersection(sys_tags()))
    files = {}
    require(len(z.infolist()) <= 5000 and sum(i.file_size for i in z.infolist()) < 64 * 1024**2)
    for entry in z.infolist():
        key = entry.filename
        path = PurePosixPath(key)
        require(not path.is_absolute() and ".." not in path.parts and "\\" not in key)
        require(not stat.S_ISLNK(entry.external_attr >> 16) and not (entry.flag_bits & 1))
        if entry.is_dir():
            continue
        require(str(path) == key and key not in files and not path.parts[0].endswith(".data"))
        require(path.name not in ("sitecustomize.py","usercustomize.py")
                and not key.endswith((".pth",".pyc",".pyo")) and not key.startswith("."))
        files[key] = z.read(entry)
    meta, = [n for n in files if n.endswith(".dist-info/METADATA")]
    prefix = meta.rsplit("/",1)[0] + "/"
    m = BytesParser().parsebytes(files[meta], headersonly=True)
    require(canonicalize_name(m["Name"]) == name and m["Version"] == version)
    require(Version(".".join(map(str,sys.version_info[:3]))) in SpecifierSet(m["Requires-Python"] or ""))
    wheel = BytesParser().parsebytes(files[prefix+"WHEEL"], headersonly=True)
    require(wheel["Wheel-Version"].startswith("1."))
    record = prefix + "RECORD"
    seen = set()
    for key, encoded, size in csv.reader(io.StringIO(files[record].decode("utf-8"))):
        require(key not in seen and key in files)
        seen.add(key)
        if key == record:
            require(not encoded and not size)
        else:
            d = base64.urlsafe_b64encode(sha256(files[key]).digest()).decode().rstrip("=")
            require(encoded == "sha256="+d and int(size) == len(files[key]))
    require(seen == files.keys())
    deps = [Requirement(v) for v in m.get_all("Requires-Dist",[])]
    require(all(d.url is None for d in deps))
    return files, deps

def verify(pins, directory):
    global phase
    phase = "host_metadata_parser"
    # Runner-supplied packaging only; never add the wheel directory to host sys.path.
    import packaging
    require(Path(packaging.__file__).resolve().is_relative_to("/usr"))
    from packaging.utils import canonicalize_name
    phase = "wheel_records"
    require(directory.is_dir() and directory.resolve(strict=True) == directory)
    require({p.name for p in directory.iterdir()} == {r[3] for r in pins.values()})
    tree, graph = {}, {}
    for name,(version,h,url,filename,size,b2) in pins.items():
        path = directory / filename
        require(path.is_file() and not path.is_symlink() and path.stat().st_size == size)
        data = path.read_bytes()
        require(sha256(data).hexdigest() == h)
        with ZipFile(io.BytesIO(data)) as z:
            items, graph[name] = payload(z,filename,name,version)
        require(tree.keys().isdisjoint(items))
        tree.update(items)
    require(sum(len(v) for v in tree.values()) < 128 * 1024**2)
    phase = "dependency_closure"
    pending, reached, edges = [("mcp","")], set(), set()
    while pending:
        parent, extra = pending.pop()
        if (parent,extra) in reached:
            continue
        reached.add((parent,extra))
        for dep in graph[parent]:
            if dep.marker is not None and not dep.marker.evaluate({"extra":extra}):
                continue
            name = canonicalize_name(dep.name)
            require(name in pins and pins[name][0] in dep.specifier)
            require(not dep.extras or (name=="pyjwt" and dep.extras=={"crypto"}))
            edges.add((parent,name))
            pending.append((name,""))
            pending.extend((name,e) for e in dep.extras)
    require({n for n,e in reached} == pins.keys() and ("pyjwt","crypto") in reached)
    require(len(edges) == 48 and ("pyjwt","cryptography") in edges)
    return tree

if __name__ == "__main__":
    try:
        require(sys.argv[1] == "download" and len(sys.argv) == 4 and sys.flags.no_site)
        download(inputs(Path(sys.argv[2])),Path(sys.argv[3]))
    except Exception:
        print("MCP SDK provisioning failed at", phase)
        sys.exit(2)
