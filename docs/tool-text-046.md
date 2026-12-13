# Local archived tool output (v0.46 comparison profile)

This Linux-only profile is **off by default**. It can withhold most or
even all log lines from the receiving model. It does not let the model
retrieve them. Use it only with a trusted, local client and local upstream
when a **plaintext** copy of each transformed tool result is acceptable.
It cannot reliably identify or redact secrets inside the tool text.
There is no remote restore endpoint, extra header, retrieval identifier
or provider call. Ordinary provider routing, off mode and tables-046 are
separate and never opt in to storing originals here.

Set HEADROOM_PROXY_TOKEN in the listener environment to a private,
random value (at least 16 visible ASCII bytes). Keep it off command lines.
Supply the same value via the client's X-Headroom-Proxy-Token header.
HEADROOM_STATELESS must be unset. Choose an existing owner-only directory
(mode 0700) and a **new**, absolute, non-symlinked child. Only literal
loopback destinations are accepted. Replace the sample upstream port
with the trusted local service's port.

    headroom native-proxy --listen 127.0.0.1:8787 \
      --upstream http://127.0.0.1:9900 --compression \
      --compression-mode tool-text-046 --tool-text-archive /private/path/run-1

The listener creates a new 0700 archive. Each 0600 file contains only
the exact UTF-8 tool string, not the HTTP request or its headers.
Filenames consist of the full SHA-256 of the shortened string, a dot,
the full SHA-256 of the original, and .txt. Only a synced, read-back
verified copy permits forwarding the shorter text. A different original
that would produce the same summary stays unmodified. Files are neither
appended nor overwritten. New transformations stop after 30 minutes;
the limit is 128 distinct records of at most 128 KiB each (16 MiB total).
**Existing files persist until the owner deletes them**, including when
the upstream request fails. After stopping the listener and recovering
what you need, remove the private archive yourself.

## Restore

Use the same local OS account. Save the exact shortened, decoded text
(not the outer JSON string or any added newline) to a mode-0600 file
in a private directory. The output must be a new file outside the archive
under a private directory. The script will not print the original.

    python3 scripts/restore_tool_text_046.py --archive /private/path/run-1 \
      --preview /private/path/preview.txt --output /private/path/original.txt

If you have the first 64 hex characters of the archived filename, pass
them with --preview-sha256 instead of --preview. The restore helper
checks ownership, permissions, uniqueness, the original SHA-256 and
read-back equality. It rejects symlinks and hard links. This protects
against mistakes, not a malicious process running as the same OS user.

## Contract and verification

Only a single tool slot is considered on /v1/messages, /v1/chat/completions
and /v1/responses. Beyond tables-046's shapes, this can be a matched
invocation and output pair, or one Responses local shell or apply-patch
output. Explicit retrieval calls, mismatched IDs, parallel calls and
unrecognized envelope fields are skipped. The rules admit
512–131072 bytes, 50–4096 lines and at most 4096 bytes per line. The
body cap for this transform is 192 KiB. Recognized logs use severity
prefixes (optionally after a space-separated timestamp), selecting
errors, failures, a single distinct warning and three lines of context
per side within the minimum ten-line adaptive budget. Standard unified
git patches must have checked hunk counts. They keep every change, two
lines of context on either side, renumbered split hunks and the native
summary. A known regular file index line can be omitted. Ambiguous
metadata, unsupported diffs, any would-be MD5 reference and unsupported
log forms are left alone. HEADROOM_LIVE_ZONE_DISABLE_ARMS honors build,
build_output, diff and git_diff here. No attempt is made to emulate
upstream prompt edits, exact model tokenizers or the full live_zone API.

Run the local synthetic comparison with the unmodified af9f752 native
proxy, its clean source tree and this port's headroom executable:

    python3 scripts/verify_tool_text_046.py --candidate /path/to/headroom \
      --native-proxy /path/to/headroom-proxy --upstream /path/to/v0.46.0

The check compares 95 labelled request bodies (83 changed, 12 inert) and
pins their SHA-256 golden, including ten paired or alternate-output cases.
It also verifies forwarded credential fields, private files and recovery
after shutdown with synthetic data. Local archival is a safety addition
of this port, not an upstream retrieval or authentication protocol.
The native long-diff retrieval hint is a separate, deliberate difference.
