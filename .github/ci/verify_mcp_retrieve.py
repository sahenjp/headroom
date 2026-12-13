"""CI-only stdio-to-loopback test for the reviewed headroom workspace executable.
Use --expect old only for the exact historical CLI artifacts; use --expect new
only with an independently verified build of the candidate and its SHA-256.
No account values, editor state, ambient URLs, or file-reading MCP calls.
"""
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import argparse, json, re, subprocess, tempfile, threading

HOST = "127.0.0.1"
OLD = {"7a3b5bd0070561efa3f5612152ba9a4da5a89edf13f40fcf23864672085e3758",
       "bd7d41a79b3f54e0bd89d50844fdd1fa683d611c6722c03674e3d12532ee10fc"}
MISS = "Original content not found (expired or never stored). Re-read the file or re-run the command to get fresh output."
EXPIRED = "Original content expired (aged out of the CCR store). Re-run the source command or re-read the file to get fresh output."

def check(condition, text):
    if not condition:
        raise RuntimeError(text)

def packed(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()

def binary_hash(path):
    return sha256(path.read_bytes()).hexdigest()

def fixtures():
    # First two are the exact success shapes used with the upstream callback.
    full = dict(original_tokens=17,original_item_count=15,compressed_item_count=2,
                tool_name="fixture-table",retrieval_count=3)
    nulls = dict(original_tokens=9,original_item_count=None,compressed_item_count=None,
                 tool_name=None,retrieval_count=1)
    clean = {}
    for key,text,metadata in [("0123456789ab","fixture 雪\n",full),
                              ("0123456789abcdef01234567",'[{"msg":"fixture"}]',nulls)]:
        yield key,200,dict(hash=key,original_content=text,**metadata),text,metadata
    more = [
        ({"found":True,"status":"found","source":"other","private":{"note":"omit"},
          "original_tokens":0,"original_item_count":0,"compressed_item_count":0,"tool_name":"a"*128,
          "retrieval_count":0},
         {"original_tokens":0,"original_item_count":0,"compressed_item_count":0,"tool_name":"a"*128,
          "retrieval_count":0}),
        ({"original_tokens":-1,"original_item_count":1.5,"compressed_item_count":"2",
          "retrieval_count":4,"tool_name":"not\nan id"},{"retrieval_count":4}),
        ({"original_tokens":None,"original_item_count":False,"compressed_item_count":2**63-1,
          "retrieval_count":2**63,"tool_name":"x"*129},{"compressed_item_count":2**63-1}),
        ({"original_item_count":{"untrusted":0},"tool_name":["omit"],"extra":"omit"},clean),
        ({"hash":"555555555555","tool_name":"wrong"},clean),
        ({"original":"legacy","tool_name":"wrong"},clean),
        ({"status":"miss","tool_name":"wrong"},clean),
        ({"error":"diagnostic","tool_name":"wrong"},clean),
        ({"original_tokens":57,"tool_name":"mcp__foo.bar-1"},{"original_tokens":57,"tool_name":"mcp__foo.bar-1"}),
        ({},clean),
    ]
    for index,(extras,expected) in enumerate(more,1):
        key=f"{index:012x}"
        text=f"fixture-{index}\n"
        yield key,200,{"hash":key,"original_content":text,**extras},text,expected
    yield "aaaaaaaaaaaa",200,"bare","bare",clean
    yield "bbbbbbbbbbbb",200,{"hash":"bbbbbbbbbbbb","original":"alias","tool_name":"wrong"},"alias",clean
    yield "cccccccccccc",200,{"original_content":"no hash","original_tokens":11},"no hash",clean
    yield "dddddddddddd",200,{"found":False,"original_content":"unavailable","original_tokens":9},None,"miss"
    yield "eeeeeeeeeeee",200,{"status":"expired","original_content":"unavailable"},None,"expired"
    yield "ffffffffffff",404,{"detail":"private"},None,"miss"
    yield "999999999999",410,{"detail":"private"},None,"expired"

class Peer(BaseHTTPRequestHandler):
    def log_message(self,*args):
        pass
    def do_GET(self):
        self.connection.settimeout(3)
        expected=self.server.cases.get(self.path)
        ok=bool(expected) and self.client_address[0]==HOST and not any(
            k in self.headers for k in ("Authorization","Cookie","Proxy-Authorization"))
        self.server.events.append(self.path if ok else "unexpected")
        if not ok:
            self.send_error(400)
            return
        status,data=expected
        self.send_response(status)
        self.send_header("Content-Type","application/json")
        self.send_header("Content-Length",str(len(data)))
        self.end_headers()
        self.wfile.write(data)

def main():
    p=argparse.ArgumentParser()
    p.add_argument("binary",type=Path)
    p.add_argument("--sha256",required=True)
    p.add_argument("--expect",choices=["old","new"],required=True)
    args=p.parse_args()
    check(args.binary.is_absolute() and not args.binary.is_symlink(),"absolute nonlink executable required")
    check(re.fullmatch("[0-9a-f]{64}",args.sha256) and binary_hash(args.binary)==args.sha256,"unknown binary")
    check((args.expect=="old")==(args.sha256 in OLD),"expectation and binary disagree")
    cases=list(fixtures())
    outgoing=[]; queries=[]; changed=0
    for i,(key,_,_,text,metadata) in enumerate(cases,1):
        queries.append({"jsonrpc":"2.0","id":i,"method":"tools/call",
                        "params":{"name":"headroom_retrieve","arguments":{"hash":key}}})
        if text is None:
            outgoing.append(dict(hash=key,outcome=metadata,error=MISS if metadata=="miss" else EXPIRED))
        else:
            output=dict(hash=key,source="proxy",original_content=text)
            if metadata:
                changed+=1
                if args.expect=="new":
                    output.update(metadata)
            outgoing.append(output)
    wire=b"".join(packed(q)+b"\n" for q in queries)
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer((HOST,0),Peer) as server:
        server.events=[]
        server.cases={"/v1/retrieve/"+key:(code,packed(body)) for key,code,body,_,_ in cases}
        check(len(cases)==len(server.cases)==19,"unique cases")
        t=threading.Thread(target=server.serve_forever,args=(.05,),daemon=True)
        t.start()
        try:
            env={**dict.fromkeys(("HOME","TMPDIR","XDG_CACHE_HOME","XDG_CONFIG_HOME","XDG_DATA_HOME",
                                   "XDG_STATE_HOME","HEADROOM_WORKSPACE_ROOT"),tmp),
                 "HEADROOM_STATELESS":"1","HEADROOM_OFFLINE":"1","HF_HUB_OFFLINE":"1",
                 "HEADROOM_DISABLE_TELEMETRY":"1","DO_NOT_TRACK":"1","AWS_EC2_METADATA_DISABLED":"true",
                 "NO_PROXY":HOST,"no_proxy":HOST,"LC_ALL":"C.UTF-8",
                 "HEADROOM_PROXY_URL":f"http://{HOST}:{server.server_port}"}
            proc=subprocess.run([args.binary,"mcp","serve"],input=wire,capture_output=True,
                                cwd=tmp,env=env,timeout=30)
            check(proc.returncode==0,"stdio process error")
        finally:
            server.shutdown()
            t.join(3)
        check(server.events==list(server.cases),"expected one ordered GET per hash")
        rows=[json.loads(x) for x in proc.stdout.splitlines()]
        check(len(rows)==len(cases),"reply count")
        actual=[]
        for index,(r,expected) in enumerate(zip(rows,outgoing),1):
            check(r["id"]==index and r["jsonrpc"]=="2.0" and "error" not in r,"invalid JSON-RPC")
            content=r["result"]["content"]
            check(r["result"]["isError"] is False and len(content)==1 and content[0]["type"]=="text","shape")
            seen=json.loads(content[0]["text"])
            check(packed(seen)==packed(expected),f"unexpected response shape at case {index}")
            actual.append(seen)
    check(binary_hash(args.binary)==args.sha256,"binary changed")
    print(json.dumps({"expected_profile":args.expect,"binary_sha256":args.sha256,
        "fixture_sha256":sha256(packed(cases)).hexdigest(),
        "output_sha256":sha256(packed(actual)).hexdigest(),"responses":len(actual),
        "single_get_per_case":True,"metadata_delta_cases":changed,
        "unchanged_controls":len(actual)-changed,"synthetic":True},sort_keys=True))

if __name__=="__main__":main()

