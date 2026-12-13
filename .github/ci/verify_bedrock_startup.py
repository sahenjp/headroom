"""Optional CI-only startup checks on the reviewed standalone binary in isolation.
No inherited environment, model IDs, credentials, endpoint access or listener.
Pass an absolute path to the trusted headroom-bedrock-native build.
"""
import os
import subprocess
import sys

if len(sys.argv) != 2 or not os.path.isabs(sys.argv[1]):
    raise SystemExit("expected an absolute binary path")
binpath = sys.argv[1]
env = {"HEADROOM_OFFLINE": "1", "AWS_EC2_METADATA_DISABLED": "true"}
controls = {"HEADROOM_PROXY_ENABLE_BEDROCK_NATIVE": "true"}
region = "HEADROOM_PROXY_BEDROCK_REGION"
endpoint = "HEADROOM_PROXY_BEDROCK_ENDPOINT"
crc = "HEADROOM_PROXY_BEDROCK_VALIDATE_EVENTSTREAM_CRC"
origin = "https://bedrock-runtime.us-east-1.amazonaws.com"
flags = ("--bedrock-endpoint", "--bedrock-region", "--bedrock-validate-eventstream-crc")
ok = ["--bedrock-region", "us-east-1", "--bedrock-endpoint=" + origin,
      "--bedrock-validate-eventstream-crc=true"]
checked = 0

def run(args, values, expected):
    global checked
    proc = subprocess.run([binpath, *args], stdin=subprocess.DEVNULL,
                          capture_output=True, timeout=5, env={**env, **values}, text=True)
    if expected is None:
        valid = not proc.returncode and not proc.stderr and all(f in proc.stdout for f in flags)
    else:
        valid = (proc.returncode == 1 and not proc.stdout and
                 proc.stderr.strip() == 'Error: "' + expected + '"')
    if not valid:
        raise SystemExit(f"unexpected CLI result in case {checked + 1}")
    checked += 1

run(["--help"], {}, None)
run(["-h"], {}, None)
run(ok, {}, "native Bedrock is off; explicit opt-in is required")
run([], controls, "set the Bedrock region")
run(ok, controls, "set a model allowlist")
run(ok, {**controls, region: "us-west-2"}, "set a model allowlist")
run([], {**controls, region: "us-east-1", endpoint: origin + "/", crc: "true"}, "set a model allowlist")
run(["--bedrock-region=us-west-2"], {**controls, endpoint: origin},
    "expected the fixed regional Bedrock endpoint")
run(["--bedrock-region=us-east-1", "--bedrock-endpoint=https://synthetic.invalid"],
    controls, "expected the fixed regional Bedrock endpoint")
run(["--bedrock-region=us-east-1", "--bedrock-validate-eventstream-crc=false"],
    controls, "Bedrock EventStream CRC validation must be true")
run([], {**controls, region: "us-east-1", crc: "false"},
    "Bedrock EventStream CRC validation must be true")
for args in (["--bedrock-region"], ["--aws-profile", "synthetic"], [*ok, "--bedrock-region=us-east-1"]):
    run(args, controls, "invalid signer arguments; see --help")
print(f"Verified {checked} offline startup checks; no serving or provider calls tested.")

