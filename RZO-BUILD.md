# RZO Nexus OS — public alpha build notes

Target: NexusS1_2, two BM1373 ASICs, ESP32-S3. This is a source preview, not a hardware-qualified firmware release. Use a fresh clone of the RZO source branch and run from its root. Docker, Git and Python 3 are required. No original firmware or private release key is needed for the unsigned build.

## Build WebUI and firmware

The following commands follow the successful public preparation build on 2026-12-06. Use a fresh checkout with no previous `sdkconfig.public-check-s3` or `build-public-check-s3`.

```bash
git submodule update --init --recursive
WEB="$PWD/main/http_server/axe-os"
BUILDER='shufps/esp-idf-builder-rs:5.3.6@sha256:6d3e4e133aad2b691dc0c0295429cd64008adee01b9d52de4002bd8d91eb406b'
docker run --rm --platform linux/amd64 \
  -e CI=true -e NG_CLI_ANALYTICS=false \
  -v "$WEB:/app" -v rzo-public-web-node-modules:/app/node_modules \
  -w /app node:22-bookworm \
  bash -c 'set -e; npm ci --no-audit --no-fund; npm run build'
python3 tools/rzo/audit-ap11-webui.py
docker run --rm --platform linux/amd64 --user root \
  -e BOARD=NEXUSS1_2 -e IDF_TARGET=esp32s3 \
  -v "$PWD:/home/builder/project" -w /home/builder/project "$BUILDER" \
  bash -c 'set -e; unset RZO_OTA_PUBKEY RZO_WWW_SHA256; idf.py -B build-public-check-s3 -D IDF_TARGET=esp32s3 -D SDKCONFIG=/home/builder/project/sdkconfig.public-check-s3 -D BUILD_WEB=OFF -D PROJECT_VER=RZO-public-alpha-buildcheck build; python tools/test_ca_bundle.py --build-dir build-public-check-s3'
```

The explicit ESP32-S3 target is mandatory; the default ESP32 target fails. The preparation build produced a 3,627,632-byte application and a 3,145,728-byte WWW partition image. These numbers describe one build, not a guarantee of byte-identical reproduction. Host regression tests passed (554); the WebUI audit checked 58 compressed files. The certificate audit checked 118 pinned roots and rejected 12 incident chains. Build warnings remain, and the dependency security review and real-device validation are incomplete. In particular, stock frequency/voltage limits are not independently validated operating recommendations.

## Signing and provenance

The source contains the offline signing implementation (`components/rust_core/examples/rzo_release_sign.rs`) and verification logic. An unsigned build does not embed a release trust key or matching WWW digest. Do not treat it as an approved OTA package. A signed release needs its own trusted external key and matching WWW image; the public key and WWW digest are provided via `RZO_OTA_PUBKEY` and `RZO_WWW_SHA256` at build time. The old project-specific signing wrapper and raw hardware register evidence are retained locally pending further review and are not necessary for the unsigned firmware build. No proprietary stock firmware image, device dump, release signing secret or personal mining configuration is intended for redistribution.

No flashing procedure or binary release is approved by these notes. See the project README for scope and known limitations.
