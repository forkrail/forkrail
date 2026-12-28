#!/usr/bin/env bash
# Where visitors come from: DB-IP's free City and ASN databases ("IP Geolocation by DB-IP",
# db-ip.com, CC BY 4.0), this month's, or last month's while DB-IP hasn't published yet.
# forkrail-geoip.service runs it as the router's user, daily; the router takes new files up by
# itself. Does nothing when the newest are there. (Like deploy/install/box/geoip.sh, on AWS.)
set -euo pipefail
dir=/var/lib/forkrail/geoip
this="$(date -u +%Y-%m)"
last="$(date -u -d "$(date -u +%Y-%m-01) -1 day" +%Y-%m)"
have="$(cat "$dir/.month" 2>/dev/null || true)"
rm -f "$dir"/.new-*
for month in "$this" "$last"; do
  [ "$have" != "$month" ] || exit 0
  for db in city asn; do
    curl -sf --max-time 900 "https://download.db-ip.com/free/dbip-$db-lite-$month.mmdb.gz" | gunzip > "$dir/.new-$db" || continue 2
    # Whole: the format's own mark is at its end.
    [ "$(stat -c %s "$dir/.new-$db")" -gt 1000000 ] && tail -c 100000 "$dir/.new-$db" | grep -qa MaxMind.com || continue 2
  done
  for db in city asn; do mv -f "$dir/.new-$db" "$dir/$db.mmdb"; done
  echo "$month" > "$dir/.month"
  echo "the databases of $month are here"
  exit 0
done
rm -f "$dir"/.new-*
echo "none for $this or $last could be fetched; visitors' countries stay as they were" >&2
exit 1
