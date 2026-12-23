#!/usr/bin/env bash
# Create the test bucket and a user whose policy allows ONLY PutObject and
# AbortMultipartUpload. Every integration test runs noark with this user:
# it is the executable proof that noark never needs read or list rights.
set -euo pipefail

MINIO_URL="${MINIO_URL:-http://127.0.0.1:9000}"
ALIAS=noarktest
BUCKET="${NOARK_TEST_BUCKET:-noark-test}"

mc alias set "$ALIAS" "$MINIO_URL" minioadmin minioadmin >/dev/null
mc mb --ignore-existing "$ALIAS/$BUCKET" >/dev/null

POLICY=$(mktemp)
cat > "$POLICY" <<JSON
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": ["s3:PutObject", "s3:AbortMultipartUpload"],
      "Resource": ["arn:aws:s3:::${BUCKET}/*"]
    }
  ]
}
JSON
mc admin policy create "$ALIAS" noark-write-only "$POLICY" >/dev/null 2>&1 || true
mc admin user add "$ALIAS" noarkwriter noarkwriter-secret >/dev/null 2>&1 || true
mc admin policy attach "$ALIAS" noark-write-only --user noarkwriter >/dev/null 2>&1 || true
rm -f "$POLICY"
echo "MinIO ready: bucket $BUCKET, write-only user noarkwriter"
