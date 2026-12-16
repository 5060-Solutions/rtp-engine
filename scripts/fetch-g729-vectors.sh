#!/usr/bin/env bash
# Download the ITU-T G.729 software package and unpack the Annex A and
# Annex B test vectors into target/g729-vectors, where the codec's bit-exactness tests
# look for them (override with G729_TEST_VECTORS).
#
# The vectors are ITU-T material and are not committed to this repository.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
dest="${G729_TEST_VECTORS:-$root/target/g729-vectors}"
url='https://www.itu.int/rec/dologin_pub.asp?lang=e&id=T-REC-G.729-201206-I!!SOFT-ZST-E&type=items'

if [[ -f "$dest/SPEECH.BIT" && -f "$dest/tstseq1a.bit" ]]; then
    echo "G.729 test vectors already in $dest"
    exit 0
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# The ITU endpoint sometimes serves an HTML error page with HTTP 200,
# which curl --retry accepts as success. Check the exact official archive
# before unpacking. A new edition needs deliberate review of the fixtures.
expected=979680ff3b52b13a5701453178efd32b53e340114638fd330fdb6669eec86620
check_archive() {
    if command -v sha256sum >/dev/null; then
        printf '%s  %s\n' "$expected" "$tmp/g729.zip" | sha256sum -c -
    else
        printf '%s  %s\n' "$expected" "$tmp/g729.zip" | shasum -a 256 -c -
    fi
}
for attempt in 1 2 3 4; do
    if curl -fsSL --connect-timeout 15 --max-time 120 -o "$tmp/g729.zip" "$url" && check_archive; then
        break
    fi
    if [[ "$attempt" == 4 ]]; then
        echo 'Unable to verify the ITU-T G.729 archive after four attempts' >&2
        exit 1
    fi
    echo "G.729 archive download or verification failed (attempt $attempt), retrying" >&2
    sleep "$((attempt * 3))"
done
# Fresh Git for Windows runners do not always include unzip. Extract
# exactly the two test directories from the verified archive on all hosts.
python=python3
if ! command -v python3 >/dev/null || [[ "${OS:-}" == Windows_NT ]]; then
    python=python
fi
"$python" - "$tmp" <<'PYTHON'
import sys
from pathlib import Path
from zipfile import ZipFile

root = Path(sys.argv[1])
with ZipFile(root / "g729.zip") as archive:
    for suffix in ("A", "B"):
        prefix = f"Software/G729_Release3/g729Annex{suffix}/test_vectors/"
        for member in archive.infolist():
            if member.filename.startswith(prefix) and not member.is_dir():
                archive.extract(member, root)
PYTHON

mkdir -p "$dest"
cp "$tmp"/Software/G729_Release3/g729AnnexA/test_vectors/* "$dest/"
cp "$tmp"/Software/G729_Release3/g729AnnexB/test_vectors/* "$dest/"
echo "G.729 Annex A and B test vectors in $dest"
