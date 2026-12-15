#!/usr/bin/env bash
set -euo pipefail
OUT_DIR="${1:-.}"
mkdir -p "$OUT_DIR"

# 1. Generate local dev CA (CA:TRUE)
openssl req -x509 -newkey rsa:2048 -nodes \
  -keyout "$OUT_DIR/ca-key.pem" \
  -out "$OUT_DIR/ca.pem" \
  -days 1 \
  -subj "/CN=Cel Dev CA" \
  -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" >/dev/null 2>&1

# 2. Generate leaf server CSR + cert (CA:FALSE + SAN)
openssl req -newkey rsa:2048 -nodes \
  -keyout "$OUT_DIR/key.pem" \
  -out "$OUT_DIR/server.csr" \
  -subj "/CN=localhost" >/dev/null 2>&1

cat > "$OUT_DIR/ext.cnf" <<'EOF'
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=DNS:localhost,IP:127.0.0.1
EOF

openssl x509 -req -in "$OUT_DIR/server.csr" \
  -CA "$OUT_DIR/ca.pem" -CAkey "$OUT_DIR/ca-key.pem" -CAcreateserial \
  -out "$OUT_DIR/cert.pem" -days 1 -extfile "$OUT_DIR/ext.cnf" >/dev/null 2>&1

echo "Generated $OUT_DIR/ca.pem, $OUT_DIR/cert.pem, $OUT_DIR/key.pem"
