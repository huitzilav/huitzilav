#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# run.sh <server> <one-way ms> <Mbit/s> <queue packets> <loss %> <command...>
# Starts a web server and the command in a network of their own, with real TCP and UDP over a shaped line,
# and counts connections and requests from the server's log afterwards. See README.md.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
if [ -z "${IN_LINE:-}" ]; then
	export SERVER=$1 MS=$2 MBIT=$3 QUEUE=$4 LOSS=$5
	shift 5
	: "${WWW:?folder with the files}" "${CERT:?folder with chain.pem and leaf.key}" "${WORK:?folder for logs}"
	RUN=$(mktemp -d "$WORK/run.XXXXXX")
	export RUN PORT=8443 TC=${TC:-tc} IN_LINE=1
	exec unshare -Urnpf --mount-proc --kill-child "$here/run.sh" "$@"
fi

line() {
	echo 1 > /proc/sys/net/ipv6/conf/all/disable_ipv6
	[ -n "${SLOWIDLE:-}" ] || echo 0 > /proc/sys/net/ipv4/tcp_slow_start_after_idle
	ip link set lo mtu 1500 up
	ip link set lo gso_max_segs 1
	ethtool -K lo tso off gso off gro off 2> /dev/null
	# Requests travel up in the first band. The film comes down in the second, with a queue of its own and the loss.
	"$TC" qdisc add dev lo root handle 1: prio bands 2 priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0
	"$TC" qdisc add dev lo parent 1:1 netem delay "${MS}ms" rate "${MBIT}mbit"
	# shellcheck disable=SC2086
	"$TC" qdisc add dev lo parent 1:2 netem delay "${MS}ms" rate "${MBIT}mbit" limit "$QUEUE" loss "${LOSS}%" ${BURST:+slot $BURST}
	for port in 8080 "$PORT"; do
		"$TC" filter add dev lo parent 1: protocol ip u32 match ip sport "$port" 0xffff flowid 1:2
	done
}

# Every log line: client port, protocol, status, bytes, range.
nginx_conf() {
	local workers=2 main="" http="" server="" files="root $WWW;" word
	local many="listen 127.0.0.1:$PORT quic reuseport; add_header Alt-Svc 'h3=\":$PORT\"; ma=3600' always; http2 on;"
	for word in $1; do
		case $word in
		requests=*) server+="keepalive_requests ${word#*=};" ;;
		idle=*) server+="keepalive_timeout ${word#*=};" ;;
		connections=*) server+="limit_conn each ${word#*=};" ;;
		status=*) server+="limit_conn_status ${word#*=};" ;;
		rate=*) server+="limit_rate ${word#*=};" ;;
		record=*) server+="ssl_buffer_size ${word#*=};" ;;
		stream=*) http+="http3_stream_buffer_size ${word#*=};" ;;
		sendfile=*) http+="sendfile ${word#*=};" ;;
		grace=*) main+="worker_shutdown_timeout ${word#*=};" ;;
		workers=*) workers=${word#*=} ;;
		proxy) files="proxy_pass http://unix:$RUN/behind;" ;;
		h1) many="" ;;
		first=*)
			# The first answer on each connection comes from a slower server.
			DELAY=${word#*=} UNIX_SOCKET=$RUN/slow "$GOSERVER" > "$RUN/slow.log" 2>> "$RUN/error.log" &
			files="if (\$connection_requests = 1) { proxy_pass http://unix:$RUN/slow; } root $WWW;"
			;;
		esac
	done
	[[ $http == *sendfile* ]] || http+="sendfile on;"
	cat <<-C
		$main
		user root; worker_processes $workers; pid $RUN/pid; error_log $RUN/error.log info;
		events { worker_connections 512; }
		http {
			log_format short '\$remote_port \$server_protocol \$status \$body_bytes_sent \$http_range \$msec \$request_time \$request_completion';
			client_body_temp_path $RUN/t1; proxy_temp_path $RUN/t2; fastcgi_temp_path $RUN/t3;
			uwsgi_temp_path $RUN/t4; scgi_temp_path $RUN/t5;
			$http
			limit_conn_zone \$binary_remote_addr zone=each:1m;
			server {
				listen 127.0.0.1:$PORT ssl; $many access_log $RUN/access.log short;
				ssl_certificate $CERT/chain.pem; ssl_certificate_key $CERT/leaf.key;
				$server
				location / { $files }
			}
			server { listen 127.0.0.1:8080; access_log $RUN/access.log short; $server location / { $files } }
			server { listen unix:$RUN/behind; access_log $RUN/behind.log short; root $WWW; }
		}
	C
}

apache_conf() {
	local m=${HTTPD_MODULES:-/usr/lib64/httpd/modules} name
	for name in mpm_event unixd authz_core log_config http2; do
		echo "LoadModule ${name}_module $m/mod_$name.so"
	done
	cat <<-C
		LoadModule ssl_module ${MOD_SSL:-$m/mod_ssl.so}
		ServerName localhost
		ServerRoot $RUN
		DefaultRuntimeDir $RUN
		PidFile $RUN/pid
		ErrorLog $RUN/error.log
		LogLevel info
		Listen 127.0.0.1:$PORT https
		Protocols h2 http/1.1
		SSLEngine on
		SSLCertificateFile $CERT/chain.pem
		SSLCertificateKeyFile $CERT/leaf.key
		SSLSessionCache none
		DocumentRoot $WWW
		<Directory $WWW>
			Options FollowSymLinks
			Require all granted
		</Directory>
		LogFormat "%{remote}p %H %>s %B %{Range}i %{msec}t %D" short
		CustomLog $RUN/access.log short
		$1
	C
}

haproxy_conf() {
	cat <<-C
		global
			log stdout format raw local0
			stats socket $RUN/admin level admin
		defaults
			mode http
			log global
			log-format "%cp %HV %ST %B %[capture.req.hdr(0)] %ts %Ta %[date(0,ms)]"
			timeout connect 5s
			timeout client 50s
			timeout server 50s
		frontend films
			bind 127.0.0.1:$PORT ssl crt $RUN/both.pem alpn h2,http/1.1
			bind quic4@127.0.0.1:$PORT ssl crt $RUN/both.pem alpn h3
			http-response set-header alt-svc "h3=\":$PORT\"; ma=3600"
			http-request capture req.hdr(Range) len 40
			default_backend go
		backend go
			server go unix@$RUN/behind
	C
	cat "$CERT/chain.pem" "$CERT/leaf.key" > "$RUN/both.pem"
}

lighttpd_conf() {
	cat <<-C
		server.modules = ("mod_openssl", "mod_accesslog", "mod_h2")
		server.document-root = "$WWW"
		server.port = $PORT
		server.bind = "127.0.0.1"
		server.pid-file = "$RUN/pid"
		server.errorlog = "$RUN/error.log"
		server.feature-flags += ("server.graceful-shutdown-timeout" => 8)
		mimetype.assign = ("" => "application/octet-stream")
		accesslog.filename = "$RUN/access.log"
		accesslog.format = "%{remote}p %H %>s %b %{Range}i"
		ssl.engine = "enable"
		ssl.pemfile = "$CERT/chain.pem"
		ssl.privkey = "$CERT/leaf.key"
	C
}

caddy_conf() {
	cat <<-C
		{
			admin unix/$RUN/admin
			auto_https off
			persist_config off
			servers {
				protocols h1 h2 h3
			}
		}
		https://localhost:$PORT {
			tls $CERT/chain.pem $CERT/leaf.key
			root * $WWW
			file_server
			log {
				output file $RUN/caddy.json
			}
		}
	C
}

# RELOAD is the command that makes the server reload gracefully.
start() {
	local kind=${SERVER%% *} rest=""
	[[ $SERVER != *" "* ]] || rest=${SERVER#* }
	export RELOAD="kill -HUP \$(cat $RUN/pid)"
	case $kind in
	nginx | nginx-mainline)
		local binary=${NGINX:-nginx}
		[ "$kind" = nginx ] || binary=${NGINX_MAINLINE:-nginx}
		nginx_conf "$rest" > "$RUN/conf"
		# nginx takes a variable of that name for a list of open sockets.
		env -u NGINX "$binary" -e "$RUN/error.log" -p "$RUN" -c "$RUN/conf" -g "daemon off;" &
		;;
	apache)
		apache_conf "$rest" > "$RUN/conf"
		RELOAD="kill -USR1 \$(cat $RUN/pid)"
		# It refuses to serve files as root.
		unshare -U --map-user=1000 --map-group=1000 "${HTTPD:-httpd}" -f "$RUN/conf" -DFOREGROUND &
		;;
	go) DELAY=$rest "$GOSERVER" > "$RUN/access.log" 2> "$RUN/error.log" & echo $! > "$RUN/pid" ;;
	haproxy)
		DELAY=$rest UNIX_SOCKET=$RUN/behind "$GOSERVER" > "$RUN/behind.log" 2> "$RUN/error.log" &
		haproxy_conf > "$RUN/conf"
		"${HAPROXY:-haproxy}" -W -f "$RUN/conf" -p "$RUN/pid" > "$RUN/access.log" 2>> "$RUN/error.log" &
		echo $! > "$RUN/pid"
		RELOAD="kill -USR2 \$(cat $RUN/pid)"
		;;
	lighttpd)
		lighttpd_conf > "$RUN/conf"
		RELOAD="kill -USR1 \$(cat $RUN/pid)"
		"${LIGHTTPD:-lighttpd}" -D -m "${LIGHTTPD_MODULES:-/usr/lib64/lighttpd}" -f "$RUN/conf" &
		;;
	caddy)
		caddy_conf > "$RUN/conf"
		RELOAD="${CADDY:-caddy} reload --force --config $RUN/conf --adapter caddyfile --address unix/$RUN/admin"
		XDG_DATA_HOME=$RUN XDG_CONFIG_HOME=$RUN "${CADDY:-caddy}" run --config "$RUN/conf" --adapter caddyfile 2> "$RUN/error.log" &
		;;
	kestrel)
		# It has no reload, so it starts again.
		RELOAD="kill -TERM \$(cat $RUN/pid)"
		(
			export LOG=$RUN/access.log LD_LIBRARY_PATH=${KESTREL_LIBS:-}
			while true; do
				"${KESTREL:-kestrel}" >> "$RUN/error.log" 2>&1 &
				echo $! > "$RUN/pid"
				wait $! || sleep 0.05
			done
		) &
		;;
	*) echo "unknown server $kind" >&2 && exit 2 ;;
	esac
	server=$!
	for _ in $(seq 200); do
		(exec 3<> "/dev/tcp/127.0.0.1/$PORT") 2> /dev/null && return
		sleep 0.05
	done
	echo "the server did not start, see $RUN" >&2
	exit 1
}

count() {
	[ ! -f "$RUN/caddy.json" ] || jq -r '[.request.remote_port, .request.proto, .status, .size, (.request.headers.Range // [""])[0]] | join(" ")' "$RUN/caddy.json" > "$RUN/access.log"
	awk '$2 ~ /^HTTP/ { n++; if (!($1 in c)) k++; c[$1]++; s[$3]++ } END {
		printf "server: connections=%d requests=%d", k, n; for (v in s) printf " %s:%d", v, s[v]
		for (p in c) if (c[p] > m) m = c[p]; print " most_on_one=" m }' "$RUN/access.log"
}

line
start
result=0
"$@" || result=$?
sleep 0.2
kill "$server"
# Caddy waits up to 30 s for connections of a client that is gone.
for _ in 1 2 3 4 5 6 7 8 9 10; do kill -0 "$server" 2> /dev/null && sleep 0.1; done
kill -KILL "$server" 2> /dev/null || true
wait "$server" 2> /dev/null || true
count
[ -n "${KEEP:-}" ] || rm -rf "$RUN"
exit $result
