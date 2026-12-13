#!/usr/bin/env bash
# Log in to ProtonVPN for Motchill and turn the tunnel on: `bash vpn-login.sh`.
# Turn it off again with `bash vpn-login.sh off`.
#
# Only the engine's requests to motchilln.me go through the VPN container (motchill-vpn);
# the rest of the server and the engine's other traffic keep the normal connection.
set -euo pipefail
cd "$(dirname "$0")"

PROXY_URL="http://motchill-vpn:8888"

# Set (or with an empty value, remove) KEY in .env, the file docker compose reads.
set_env() {
  touch .env
  grep -v "^$1=" .env > .env.tmp || true
  if [ -n "$2" ]; then printf '%s=%s\n' "$1" "$2" >> .env.tmp; fi
  mv .env.tmp .env
  chmod 600 .env
}

if [ "${1:-}" = "off" ]; then
  set_env MOTCHILL_PROXY ""
  docker compose up -d avs-api
  docker compose --profile vpn stop motchill-vpn || true
  echo "Đã tắt VPN cho Motchill. Nhà mạng chặn Motchill, nên nguồn này ngừng chạy cho tới khi bật lại: bash vpn-login.sh"
  exit 0
fi

echo "== Đăng nhập ProtonVPN cho Motchill =="
echo "Cách đăng nhập:"
echo "  1) OpenVPN: tên đăng nhập + mật khẩu OpenVPN (KHÔNG phải mật khẩu tài khoản Proton),"
echo "     xem ở https://account.proton.me/u/0/vpn/OpenVpn"
echo "  2) WireGuard: dòng PrivateKey trong file cấu hình tạo ở https://account.proton.me/u/0/vpn/WireGuard"
read -rp "Chọn 1 hoặc 2 [1]: " method
method="${method:-1}"

umask 077
: > vpn.env.tmp
case "$method" in
  1)
    read -rp "Tên đăng nhập OpenVPN: " user
    read -rsp "Mật khẩu OpenVPN: " password; echo
    [ -n "$user" ] && [ -n "$password" ] || { echo "Thiếu tên hoặc mật khẩu."; rm -f vpn.env.tmp; exit 1; }
    printf "VPN_TYPE=openvpn\nOPENVPN_USER='%s'\nOPENVPN_PASSWORD='%s'\n" "$user" "$password" >> vpn.env.tmp
    ;;
  2)
    read -rsp "PrivateKey WireGuard: " key; echo
    [ -n "$key" ] || { echo "Thiếu PrivateKey."; rm -f vpn.env.tmp; exit 1; }
    printf "VPN_TYPE=wireguard\nWIREGUARD_PRIVATE_KEY='%s'\n" "$key" >> vpn.env.tmp
    ;;
  *)
    echo "Chỉ chọn 1 hoặc 2."; rm -f vpn.env.tmp; exit 1
    ;;
esac

read -rp "Tài khoản Proton miễn phí? [Y/n]: " free
case "${free:-y}" in [Nn]*) ;; *) echo "FREE_ONLY=on" >> vpn.env.tmp ;; esac
read -rp "Quốc gia máy chủ (bỏ trống để tự chọn; vd: Japan, Singapore, Netherlands): " country
if [ -n "$country" ]; then printf "SERVER_COUNTRIES='%s'\n" "$country" >> vpn.env.tmp; fi
mv vpn.env.tmp vpn.env
chmod 600 vpn.env

echo "Đang bật VPN..."
docker compose --profile vpn up -d --force-recreate motchill-vpn
status=starting
for _ in $(seq 1 60); do
  status=$(docker inspect -f '{{.State.Health.Status}}' motchill-vpn 2>/dev/null || echo starting)
  [ "$status" = healthy ] && break
  sleep 2
done
if [ "$status" != healthy ]; then
  echo "VPN chưa kết nối được (sai thông tin đăng nhập hoặc máy chủ). Nhật ký gần nhất:"
  docker logs --tail 25 motchill-vpn
  exit 1
fi
docker logs motchill-vpn 2>&1 | grep -i "public ip" | tail -n 1 || true

set_env MOTCHILL_PROXY "$PROXY_URL"
docker compose up -d avs-api
sleep 3
code=$(curl -s -o /dev/null -m 40 -w '%{http_code}' 'http://127.0.0.1:8095/api/mc/list?path=phim&page=2' || true)
if [ "$code" = 200 ]; then
  echo "Xong: engine đọc Motchill qua VPN (thử danh sách phim: $code)."
else
  echo "VPN đã bật nhưng engine chưa đọc được Motchill (mã $code). Thử quốc gia khác: bash vpn-login.sh"
  exit 1
fi
