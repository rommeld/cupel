#!/bin/sh
# Compare the public URLs, including directory indexes, with this checkout.
set -eu
body=$(mktemp)
trap 'rm -f "$body"' EXIT
for file in website/*.html website/favicon.ico website/assets/* website/documentation/*.html; do
    path=${file#website/}
    url="https://cupel.si/${path%index.html}"
    echo "Checking $url"
    curl -fsS --max-time 30 --retry 2 -H 'Cache-Control: no-cache' -o "$body" "$url"
    cmp "$file" "$body"
done
