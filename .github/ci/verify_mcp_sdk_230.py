"""CI-only local MCP transport checks for an isolated, single-tenant fixture."""
import asyncio
from contextlib import contextmanager
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, HTTPServer
from importlib import metadata
from pathlib import Path
import base64, http.client, json, os, re, socket, subprocess, sys, tempfile, threading, time

HOST = "127.0.0.1"
BIN = Path("/bin/headroom")
SDK = Path("/sdk")
LOCK = Path("/checks/mcp_sdk_230.lock")
EXE = "db0dfa36b8f424325e35dc4b35a5056c044654f9a681ac6a31b2330c53c0ce10"
LOCK_SHA = "a580309075b69225abe6ce479096440f11e099ae68b63a7ec80b5d8030d85bd2"
PEERS = (
    dict(hash="0123456789ab", original_content="fixture 雪\n", original_tokens=17,
         original_item_count=15, compressed_item_count=2, tool_name="fixture-table", retrieval_count=3),
    dict(hash="0123456789abcdef01234567", original_content='[{"msg":"fixture"}]', original_tokens=9,
         original_item_count=None, compressed_item_count=None, tool_name=None, retrieval_count=1),
)
phase = "setup"
category = "platform"
def require(value):
    if not value:
        raise ValueError("fixture check")
def digest(p):
    return sha256(p.read_bytes()).hexdigest()
def canonical(value):
    return json.dumps(value, sort_keys=True, ensure_ascii=False, allow_nan=False, separators=(",", ":"))
def normalized(name):
    return re.sub(r"[-_.]+", "-", name).lower()

def prepare():
    global phase, category
    require(sys.version_info[:2] == (3, 12) and sys.flags.isolated and sys.flags.no_site)
    require(sys.implementation.name == "cpython")
    require(sys.platform == "linux" and os.uname().machine == "x86_64")
    category = "loopback"
    require({s for _,s in socket.if_nameindex()} == {"lo"})
    category = "runtime_pin"
    require(not BIN.is_symlink() and digest(BIN) == EXE and digest(LOCK) == LOCK_SHA)
    phase = "packages"
    category = "lock"
    pins = dict(line.split(" ", 1)[0].split("==") for line in LOCK.read_text().splitlines())
    category = "inventory"
    dists = list(metadata.distributions(path=[str(SDK)]))
    require(len(dists) == len(pins) == 28)
    category = "versions"
    require({normalized(d.name): d.version for d in dists} == pins)
    category = "records"
    records = {}
    for d in dists:
        if normalized(d.name) not in ("mcp", "mcp-types"):
            continue
        record = d.read_text("RECORD")
        require(record is not None and d.version == "2.3.0")
        records[normalized(d.name)] = sha256(record.encode()).hexdigest()
        count = 0
        for file in d.files or []:
            # Never resolve entry points, scripts or files outside the two import packages.
            if file.parts[0] not in ("mcp", "mcp_types"):
                continue
            require(".." not in file.parts and not file.is_absolute())
            path = Path(file.locate())
            require(path.is_relative_to(SDK) and path.resolve(strict=True) == path and path.is_file())
            require(file.hash and file.hash.mode == "sha256")
            require(base64.urlsafe_b64encode(sha256(path.read_bytes()).digest()).decode().rstrip("=")
                    == file.hash.value)
            count += 1
        require(count > 0)
    require(set(records) == {"mcp", "mcp-types"})
    category = "sdk_import"
    sys.path.insert(0, str(SDK))
    import mcp, mcp_types
    category = "module_origin"
    for module in (mcp, mcp_types):
        require(Path(module.__file__).resolve().is_relative_to(SDK))
    return mcp, records

class Fake(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass
    def handle_one_request(self):
        self.connection.settimeout(4)
        super().handle_one_request()
    def do_GET(self):
        pos = len(self.server.events)
        if not (self.server.allow and pos < len(PEERS)
                and self.path == "/v1/retrieve/" + PEERS[pos]["hash"]
                and self.client_address[0] == HOST
                and all(h not in self.headers for h in ("Authorization","Proxy-Authorization","Cookie"))):
            self.server.events.append(False)
            self.send_error(400)
            return
        self.server.events.append(True)
        body = canonical(PEERS[pos]).encode()
        self.send_response(200)
        self.send_header("Content-Type","application/json")
        self.send_header("Content-Length",str(len(body)))
        self.end_headers()
        self.wfile.write(body)

class Local(HTTPServer):
    def get_request(self):
        conn, addr = super().get_request()
        self.connections += 1
        return conn, addr

@contextmanager
def listener(stdio):
    with Local((HOST,0), Fake) as server:
        server.allow = stdio
        server.events = []
        server.connections = 0
        worker = threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True)
        worker.start()
        try:
            yield f"http://{HOST}:{server.server_port}"
        finally:
            server.shutdown()
            worker.join(6)
            require(not worker.is_alive())
        expected = 2 if stdio else 0
        require(server.connections == expected and server.events == [True] * expected)

@contextmanager
def serve_http(fake, env, temp):
    with socket.socket() as s1, socket.socket() as s2:
        s1.bind((HOST,0))
        s2.bind((HOST,0))
        proxy, rpc = s1.getsockname()[1], s2.getsockname()[1]
    args = [str(BIN),"proxy","--host",HOST,"--port",str(proxy),"--mcp-port",str(rpc),
            "--openai-api-url",fake,"--anthropic-api-url",fake]
    with subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                          stderr=subprocess.DEVNULL, cwd=temp, env=env) as proc:
        try:
            for _ in range(80):
                require(proc.poll() is None)
                conn = http.client.HTTPConnection(HOST,rpc,timeout=0.4)
                try:
                    conn.request("GET","/health")
                    reply = conn.getresponse()
                    require(reply.status == 200 and json.loads(reply.read(4096))
                            == {"status":"healthy","service":"headroom-mcp"})
                    break
                except ConnectionRefusedError:
                    time.sleep(0.05)
                finally:
                    conn.close()
            else:
                raise TimeoutError()
            yield f"http://{HOST}:{rpc}/mcp"
            require(proc.poll() is None)
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(4)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(4)
                    raise

async def call(client, name, fields):
    result = await client.call_tool(name, fields)
    require(result.is_error is False and len(result.content) == 1 and result.content[0].type == "text")
    data = json.loads(result.content[0].text)
    require(type(data) is dict and "error" not in data)
    return data

async def check_client(mcp, target, stdio, stats, mode):
    global phase
    phase = "connect"
    async with mcp.Client(target, mode=mode, read_timeout_seconds=6.0) as client:
        phase = "negotiation"
        require(client.protocol_version == "2024-11-05" and client.session.initialize_result is not None)
        require(client.server_info.name == "headroom" and client.server_info.version == "0.1.0")
        require(client.server_capabilities.tools is not None)
        phase = "registry"
        page = await client.list_tools()
        expected = [("headroom_compress","content"),("headroom_retrieve","hash")]
        if stats:
            expected.append(("headroom_stats",None))
        require(page.next_cursor is None and len(page.tools) == len(expected))
        for tool, (name, key) in zip(page.tools, expected, strict=True):
            require(tool.name == name)
            schema = tool.input_schema
            require(schema["type"] == "object" and schema["required"] == ([key] if key else []))
            require(set(schema["properties"]) == ({key} if key else set()))
            if key:
                require(schema["properties"][key]["type"] == "string")
        if stdio:
            phase = "known_proxy"
            for row in PEERS:
                value = await call(client, "headroom_retrieve", {"hash":row["hash"]})
                require(canonical(value) == canonical(dict(row,source="proxy")))
        phase = "synthetic_store"
        original = canonical([{"id":i,"msg":"plain object "+s}
                              for i,s in enumerate(("zero","one","two","three"))]
                             + [{"id":4,"payload":"Abc123+/"*150},"plain scalar for mixing"])
        comp = await call(client,"headroom_compress",{"content":original})
        require(comp["transforms"] == ["smart_crusher"] and comp["tokens_saved"] > 0)
        key = comp["hash"]
        require(sha256(original.encode()).hexdigest() == "14a404c98b6b42c65519ed2184325b0da90fc981cd2b474e485a324e392cda7f")
        require(key == "14a404c98b6b42c65519ed21")
        phase = "known_local"
        got = await call(client,"headroom_retrieve",{"hash":key})
        require(set(got) == {"hash","source","original_content","original_item_count",
                             "compressed_item_count","retrieval_count"})
        require(got["source"] == "local" and got["hash"] == key and got["original_content"] == original)
        require(type(got["retrieval_count"]) is int and got["retrieval_count"] == 1)
        require(got["original_item_count"] is None and got["compressed_item_count"] is None)
        phase = "close"

async def case(mcp, transport, stats, mode):
    global phase
    phase = "setup_peer"
    stdio = transport == "stdio"
    with tempfile.TemporaryDirectory(dir="/tmp") as temp, listener(stdio) as fake:
        env = dict.fromkeys(("HOME","TMPDIR","XDG_CACHE_HOME","XDG_CONFIG_HOME","XDG_STATE_HOME",
                             "XDG_DATA_HOME","HEADROOM_WORKSPACE_ROOT","HEADROOM_WORKSPACE_DIR"),temp)
        env.update(PATH="/usr/bin:/bin",LANG="C.UTF-8",HEADROOM_OFFLINE="1",HF_HUB_OFFLINE="1",
                   HEADROOM_DISABLE_TELEMETRY="1",DO_NOT_TRACK="1",AWS_EC2_METADATA_DISABLED="true",
                   NO_PROXY=HOST,no_proxy=HOST,HEADROOM_MCP_READ="off",
                   HEADROOM_MCP_STATS="on" if stats else "off")
        if stdio:
            target = mcp.StdioServerParameters(command=str(BIN),
                        args=["mcp","serve","--proxy-url",fake],env=env,cwd=temp)
            await check_client(mcp,target,stdio,stats,mode)
        else:
            with serve_http(fake,env,temp) as target:
                await check_client(mcp,target,stdio,stats,mode)
        phase = "peer_counts"

def main():
    mcp, records = prepare()
    rows = []
    for transport in ("stdio","http"):
        for mode in ("auto","legacy"):
            for stats in (True,False):
                row = dict(transport=transport,mode=mode,stats=stats)
                try:
                    asyncio.run(asyncio.wait_for(case(mcp,transport,stats,mode),timeout=24))
                    row.update(status="pass",version="2024-11-05",tools=3 if stats else 2,
                               local_retrieval=1,peer_gets=2 if transport=="stdio" else 0)
                except Exception:
                    row.update(status="error",phase=phase)
                rows.append(row)
    require(digest(BIN)==EXE)
    print(canonical(dict(sdk="2.3.0",binary=EXE,records=records,synthetic=True,rows=rows)))
    return int(any(row["status"] != "pass" for row in rows))

if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as exc:
        if category == "sdk_import":
            category = {
                ModuleNotFoundError:"missing_module", ImportError:"import_error",
                FileNotFoundError:"missing_file", PermissionError:"permission",
                KeyError:"key_error", ValueError:"value_error", OSError:"os_error",
            }.get(type(exc), "sdk_import")
        print(canonical(dict(status="setup_error",phase=phase,category=category)))
        sys.exit(2)
