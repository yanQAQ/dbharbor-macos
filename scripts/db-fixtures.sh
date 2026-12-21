#!/usr/bin/env bash
# DBHarbor 的 Docker 夹具：MySQL、PostgreSQL、MariaDB（都带 TLS），以及两台 SSH 服务器。
#
#   scripts/db-fixtures.sh up     启动（已经在跑就复用），等待就绪，并把连接信息打印出来（密码打码）
#   scripts/db-fixtures.sh run    带着夹具的环境变量运行 cargo test（在 src-tauri 里）
#   scripts/db-fixtures.sh run …  带着夹具的环境变量、在仓库根目录运行后面的命令，例如：
#                                    scripts/db-fixtures.sh run python3 scripts/smoke.py
#                                  注意当前目录是仓库根目录：要直接跑 cargo，得自己指明
#                                  cargo test --manifest-path src-tauri/Cargo.toml
#   scripts/db-fixtures.sh env    只打印夹具的环境变量（含测试密码，可以 source；别把它写进日志）
#   scripts/db-fixtures.sh down   删除容器、网络和生成的证书
#
# 没装 Docker 或守护进程没在跑时，up 直接报错退出；cargo test 在没有这些环境变量时
# 会跳过依赖夹具的测试并说明原因（见 src-tauri/src/drivers/fixture.rs）。
#
# 网络：dbharbor-back 上是数据库和"内层" sshd；dbharbor-front 上是"跳板" sshd。
# 跳板 sshd 同时接在两个网络上，数据库只以容器名对外提供（宿主机上解析不到），
# 所以隧道测试里的连接一定是真的经过了 SSH。

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
STATE="$ROOT/src-tauri/target/db-fixtures"
CERTS="$STATE/certs"
SSH_BUILD="$STATE/sshd"

NETWORK_FRONT=dbharbor-front
NETWORK_BACK=dbharbor-back

MYSQL_CONTAINER=dbharbor-mysql
POSTGRES_CONTAINER=dbharbor-postgres
MARIADB_CONTAINER=dbharbor-mariadb
REDIS_CONTAINER=dbharbor-redis
MONGO_CONTAINER=dbharbor-mongo
MSSQL_CONTAINER=dbharbor-mssql
SSHD_JUMP=dbharbor-sshd-jump
SSHD_INNER=dbharbor-sshd-inner

# 宿主机端口选不常用的，免得和本机自己装的数据库冲突
MYSQL_PORT=13306
POSTGRES_PORT=15432
MARIADB_PORT=13307
REDIS_PORT=16380
REDIS_TLS_PORT=16381
MONGO_PORT=27018
MSSQL_PORT=14330
SSHD_JUMP_PORT=2232

# 夹具里一律用这组账号；它们只存在于测试容器里。
# 三个密码故意起得和账号、库名、项目名都不沾边：冒烟脚本靠"配置文件里任何地方都不该出现这些值"
# 判断凭据有没有泄漏，密码要是恰好等于账号、库名或者出现在路径里，就分不清是泄漏还是巧合
DB_USER=dbharbor
DB_PASSWORD=fixture-db-pass
SSH_USER=dbharbor
SSH_PASSWORD=fixture-ssh-pass
SSH_KEY_PASSPHRASE=fixture-key-pass

# SQL Server 的 sa 密码策略要求至少 3 类字符（大小写、数字、符号），仅用于容器初始化创建 dbharbor 登录
MSSQL_SA_PASSWORD="Dbh@rbor9-SaPass"

MARIADB_IMAGE=mariadb:11.4
REDIS_IMAGE=redis:7-alpine
MONGO_IMAGE=mongo:7.0
MSSQL_IMAGE=mcr.microsoft.com/azure-sql-edge:latest

log() { printf '[db-fixtures] %s\n' "$*" >&2; }

running() { [ -n "$(docker ps -q -f "name=^$1\$")" ]; }

# 从 Docker Hub 拉镜像偶尔会以 EOF 失败，重试几次
pull_with_retry() {
  local image="$1" tries="${2:-8}"
  for _ in $(seq 1 "$tries"); do
    if docker pull "$image" >/dev/null 2>&1; then return 0; fi
    sleep 3
  done
  return 1
}

ensure_image() {
  local image="$1" tries="${2:-8}"
  docker image inspect "$image" >/dev/null 2>&1 && return 0
  log "拉取镜像 $image"
  pull_with_retry "$image" "$tries"
}

make_certs() {
  mkdir -p "$CERTS"
  local need_ca=0
  local need_server=0
  if [ ! -f "$CERTS/ca.pem" ] || [ ! -f "$CERTS/ca-key.pem" ] || [ ! -f "$CERTS/wrong-ca.pem" ]; then
    need_ca=1
    need_server=1
  elif [ ! -f "$CERTS/server.cnf" ] || [ ! -f "$CERTS/server.pem" ] || [ ! -f "$CERTS/server-key.pem" ] || ! grep -q "DNS:$REDIS_CONTAINER" "$CERTS/server.cnf" || ! grep -q "DNS:$MONGO_CONTAINER" "$CERTS/server.cnf" || ! grep -q "DNS:$MSSQL_CONTAINER" "$CERTS/server.cnf"; then
    # 沿用已有 CA，仅增补新数据源容器的 SAN 并重签服务器证书，避免影响正在运行的旧容器
    need_server=1
  fi
  if [ "$need_ca" -eq 1 ]; then
    log "生成测试用的 CA（用于签发各夹具容器服务器证书）"
    openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj "/CN=DBHarbor Test CA" \
      -keyout "$CERTS/ca-key.pem" -out "$CERTS/ca.pem" >/dev/null 2>&1
    # 一份不受信任的 CA，用来验证"填错 CA 时必须连不上"
    openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj "/CN=DBHarbor Wrong CA" \
      -keyout "$CERTS/wrong-ca-key.pem" -out "$CERTS/wrong-ca.pem" >/dev/null 2>&1
  fi
  if [ "$need_server" -eq 1 ]; then
    log "生成测试用服务器证书（SAN：localhost、127.0.0.1、各夹具容器名）"
    cat > "$CERTS/server.cnf" <<CONF
[req]
distinguished_name = dn
req_extensions = ext
prompt = no
[dn]
CN = localhost
[ext]
subjectAltName = DNS:localhost,DNS:$MYSQL_CONTAINER,DNS:$POSTGRES_CONTAINER,DNS:$MARIADB_CONTAINER,DNS:$REDIS_CONTAINER,DNS:dbharbor-mongo,DNS:dbharbor-mssql,IP:127.0.0.1
CONF
    openssl req -newkey rsa:2048 -nodes -subj "/CN=localhost" \
      -keyout "$CERTS/server-key.pem" -out "$CERTS/server.csr" >/dev/null 2>&1 \
      -config "$CERTS/server.cnf"
    openssl x509 -req -in "$CERTS/server.csr" -CA "$CERTS/ca.pem" -CAkey "$CERTS/ca-key.pem" \
      -CAcreateserial -days 3650 -out "$CERTS/server.pem" -extfile "$CERTS/server.cnf" \
      -extensions ext >/dev/null 2>&1
    chmod 644 "$CERTS/server-key.pem"
  fi
  # MongoDB 需要证书与私钥合并后的 PEM 文件
  if [ ! -f "$CERTS/server-combined.pem" ] || [ "$CERTS/server.pem" -nt "$CERTS/server-combined.pem" ]; then
    cat "$CERTS/server.pem" "$CERTS/server-key.pem" > "$CERTS/server-combined.pem"
    chmod 644 "$CERTS/server-combined.pem"
  fi
}

make_ssh_key() {
  mkdir -p "$STATE/ssh"
  if [ -f "$STATE/ssh/id_ed25519" ]; then return; fi
  log "生成带口令的测试用 SSH 私钥"
  ssh-keygen -q -t ed25519 -N "$SSH_KEY_PASSPHRASE" -C dbharbor-fixture \
    -f "$STATE/ssh/id_ed25519" >/dev/null
}

build_sshd_image() {
  mkdir -p "$SSH_BUILD"
  # 镜像已存在且构建输入（Dockerfile 与公钥）未变时直接复用，避免无谓触发 buildx 访问远端索引
  if docker image inspect dbharbor/sshd:local >/dev/null 2>&1 \
    && cmp -s "$ROOT/docker/sshd/Dockerfile" "$SSH_BUILD/Dockerfile" 2>/dev/null \
    && cmp -s "$STATE/ssh/id_ed25519.pub" "$SSH_BUILD/authorized_keys" 2>/dev/null; then
    return 0
  fi
  cp "$ROOT/docker/sshd/Dockerfile" "$SSH_BUILD/Dockerfile"
  cp "$STATE/ssh/id_ed25519.pub" "$SSH_BUILD/authorized_keys"
  # SSH 密码只在本脚本里定义，构建时传进去，镜像里不留第二份
  local mirror=mirrors.ustc.edu.cn
  if [ "${CI:-}" = "true" ]; then mirror=dl-cdn.alpinelinux.org; fi
  (cd "$SSH_BUILD" && docker build -q --build-arg "APK_MIRROR=$mirror" \
    --build-arg "SSH_PASSWORD=$SSH_PASSWORD" -t dbharbor/sshd:local . >/dev/null) \
    || { log "构建 sshd 镜像失败"; exit 1; }
}

wait_for() {
  local name="$1" command="$2" tries="${3:-60}"
  for _ in $(seq 1 "$tries"); do
    if docker exec "$name" sh -c "$command" >/dev/null 2>&1; then return 0; fi
    sleep 1
  done
  log "$name 在 $tries 秒内没有就绪"
  docker logs --tail 20 "$name" >&2 || true
  return 1
}

fingerprint_of() {
  docker exec "$1" sh -c 'ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub' | awk '{print $2}'
}

up() {
  docker info >/dev/null || { log "Docker 守护进程没有在跑"; exit 1; }
  local mysql_image=mysql:8.0 postgres_image=postgres:16-alpine
  ensure_image "$mysql_image" || { log "拉取 $mysql_image 失败，无法启动 MySQL 夹具"; exit 1; }
  ensure_image "$postgres_image" || { log "拉取 $postgres_image 失败，无法启动 PostgreSQL 夹具"; exit 1; }
  ensure_image "$REDIS_IMAGE" || { log "拉取 $REDIS_IMAGE 失败，无法启动 Redis 夹具"; exit 1; }
  ensure_image "$MONGO_IMAGE" || { log "拉取 $MONGO_IMAGE 失败，无法启动 MongoDB 夹具"; exit 1; }
  ensure_image "$MSSQL_IMAGE" || { log "拉取 $MSSQL_IMAGE 失败，无法启动 SQL Server 夹具"; exit 1; }
  make_certs
  make_ssh_key
  build_sshd_image

  docker network inspect "$NETWORK_FRONT" >/dev/null 2>&1 || docker network create "$NETWORK_FRONT" >/dev/null
  docker network inspect "$NETWORK_BACK" >/dev/null 2>&1 || docker network create "$NETWORK_BACK" >/dev/null

  if ! running "$MYSQL_CONTAINER"; then
    log "启动 $MYSQL_CONTAINER"
    # MySQL 8 的镜像默认开着 binlog，不放宽的话没有 SUPER 的账号建不了触发器和函数（错误 1419），
    # 测试里的触发器内省就没法做。这一项只对测试容器有意义
    docker run -d --name "$MYSQL_CONTAINER" --network "$NETWORK_BACK" \
      -p "127.0.0.1:$MYSQL_PORT:3306" \
      -e MYSQL_ROOT_PASSWORD="$DB_PASSWORD" -e MYSQL_DATABASE=dbharbor \
      -e MYSQL_USER="$DB_USER" -e MYSQL_PASSWORD="$DB_PASSWORD" \
      -v "$CERTS:/certs:ro" \
      mysql:8.0 \
      --default-authentication-plugin=mysql_native_password \
      --log-bin-trust-function-creators=1 \
      --ssl-ca=/certs/ca.pem --ssl-cert=/certs/server.pem --ssl-key=/certs/server-key.pem \
      --character-set-server=utf8mb4 --collation-server=utf8mb4_0900_ai_ci >/dev/null
  fi
  if ! running "$POSTGRES_CONTAINER"; then
    log "启动 $POSTGRES_CONTAINER"
    docker run -d --name "$POSTGRES_CONTAINER" --network "$NETWORK_BACK" \
      -p "127.0.0.1:$POSTGRES_PORT:5432" \
      -e POSTGRES_USER="$DB_USER" -e POSTGRES_PASSWORD="$DB_PASSWORD" -e POSTGRES_DB=dbharbor \
      -v "$CERTS:/certs:ro" \
      postgres:16-alpine sh -c '
        install -d -m 700 -o postgres -g postgres /var/lib/postgresql/keys
        install -m 600 -o postgres -g postgres /certs/server-key.pem /var/lib/postgresql/keys/server-key.pem
        install -m 644 -o postgres -g postgres /certs/server.pem /var/lib/postgresql/keys/server.pem
        exec docker-entrypoint.sh postgres -c ssl=on \
          -c ssl_cert_file=/var/lib/postgresql/keys/server.pem \
          -c ssl_key_file=/var/lib/postgresql/keys/server-key.pem' >/dev/null
  fi
  # MariaDB 夹具是可选的：拉不到镜像就跳过它，相关的测试在环境变量缺失时跳过并说明原因
  if ! running "$MARIADB_CONTAINER"; then
    if ensure_image "$MARIADB_IMAGE" 3; then
      log "启动 $MARIADB_CONTAINER"
      docker run -d --name "$MARIADB_CONTAINER" --network "$NETWORK_BACK" \
        -p "127.0.0.1:$MARIADB_PORT:3306" \
        -e MARIADB_ROOT_PASSWORD="$DB_PASSWORD" -e MARIADB_DATABASE=dbharbor \
        -e MARIADB_USER="$DB_USER" -e MARIADB_PASSWORD="$DB_PASSWORD" \
        -v "$CERTS:/certs:ro" \
        mariadb:11.4 \
        --ssl-ca=/certs/ca.pem --ssl-cert=/certs/server.pem --ssl-key=/certs/server-key.pem \
        --character-set-server=utf8mb4 --collation-server=utf8mb4_unicode_ci >/dev/null
    else
      log "拉不到 ${MARIADB_IMAGE}，本次跳过 MariaDB 夹具（相关测试会跳过并说明原因）"
    fi
  fi
  if ! running "$REDIS_CONTAINER"; then
    # 容器可能上次异常退出停留在 Exited 状态，先移除再重建避免同名冲突
    docker rm -f "$REDIS_CONTAINER" >/dev/null 2>&1 || true
    log "启动 $REDIS_CONTAINER（明文 6379 + TLS 6380，带密码认证）"
    docker run -d --name "$REDIS_CONTAINER" --network "$NETWORK_BACK" \
      -p "127.0.0.1:$REDIS_PORT:6379" \
      -p "127.0.0.1:$REDIS_TLS_PORT:6380" \
      -v "$CERTS:/certs:ro" \
      "$REDIS_IMAGE" \
      redis-server --port 6379 --tls-port 6380 \
      --tls-cert-file /certs/server.pem --tls-key-file /certs/server-key.pem \
      --tls-ca-cert-file /certs/ca.pem --tls-auth-clients no \
      --requirepass "$DB_PASSWORD" >/dev/null
  fi
  if ! running "$MONGO_CONTAINER"; then
    docker rm -f "$MONGO_CONTAINER" >/dev/null 2>&1 || true
    log "启动 $MONGO_CONTAINER（SCRAM 认证 + allowTLS）"
    docker run -d --name "$MONGO_CONTAINER" --network "$NETWORK_BACK" \
      -p "127.0.0.1:$MONGO_PORT:27017" \
      -e MONGO_INITDB_ROOT_USERNAME="$DB_USER" \
      -e MONGO_INITDB_ROOT_PASSWORD="$DB_PASSWORD" \
      -e MONGO_INITDB_DATABASE=dbharbor \
      -v "$CERTS:/certs:ro" \
      "$MONGO_IMAGE" \
      mongod --bind_ip_all --auth \
      --tlsMode allowTLS \
      --tlsCertificateKeyFile /certs/server-combined.pem \
      --tlsCAFile /certs/ca.pem \
      --tlsAllowConnectionsWithoutCertificates >/dev/null
  fi
  if ! running "$MSSQL_CONTAINER"; then
    docker rm -f "$MSSQL_CONTAINER" >/dev/null 2>&1 || true
    mkdir -p "$STATE/mssql"
    cat > "$STATE/mssql/mssql.conf" <<CONF
[network]
tlscert = /certs/server.pem
tlskey = /certs/server-key.pem
tlsprotocols = 1.2
forceencryption = 0
CONF
    chmod 644 "$STATE/mssql/mssql.conf"
    log "启动 $MSSQL_CONTAINER（Azure SQL Edge + TLS 1.2，允许明文与 TLS 握手）"
    docker run -d --name "$MSSQL_CONTAINER" --network "$NETWORK_BACK" \
      -p "127.0.0.1:$MSSQL_PORT:1433" \
      -e ACCEPT_EULA=1 \
      -e MSSQL_SA_PASSWORD="$MSSQL_SA_PASSWORD" \
      -e MSSQL_PID=Developer \
      -v "$CERTS:/certs:ro" \
      -v "$STATE/mssql/mssql.conf:/var/opt/mssql/mssql.conf:ro" \
      "$MSSQL_IMAGE" >/dev/null
  fi
  if ! running "$SSHD_JUMP"; then
    log "启动 ${SSHD_JUMP}（同时接在前后两个网络上）"
    docker run -d --name "$SSHD_JUMP" --network "$NETWORK_FRONT" \
      -p "127.0.0.1:$SSHD_JUMP_PORT:22" dbharbor/sshd:local >/dev/null
    docker network connect "$NETWORK_BACK" "$SSHD_JUMP"
  fi
  if ! running "$SSHD_INNER"; then
    log "启动 ${SSHD_INNER}（不对宿主机开放端口，只能经跳板机到达）"
    docker run -d --name "$SSHD_INNER" --network "$NETWORK_FRONT" dbharbor/sshd:local >/dev/null
    docker network connect "$NETWORK_BACK" "$SSHD_INNER"
  fi

  # 按地址（而不是本机套接字）探活：镜像初始化时会先起一个只听套接字的临时服务器，
  # 它也回应 ping，按套接字探会在真正的服务器起来之前就当作就绪
  wait_for "$MYSQL_CONTAINER" 'mysqladmin ping -h127.0.0.1 -u"$MYSQL_USER" -p"$MYSQL_PASSWORD" --silent' 90
  wait_for "$POSTGRES_CONTAINER" 'pg_isready -U dbharbor -d dbharbor' 90
  if running "$MARIADB_CONTAINER"; then
    wait_for "$MARIADB_CONTAINER" 'healthcheck.sh --connect --innodb_initialized' 90
  fi
  wait_for "$REDIS_CONTAINER" "redis-cli -a '$DB_PASSWORD' --no-auth-warning ping | grep -q PONG" 30
  wait_for "$MONGO_CONTAINER" "mongosh --quiet -u '$DB_USER' -p '$DB_PASSWORD' --authenticationDatabase admin --eval 'db.adminCommand({ ping: 1 }).ok' | grep -q 1" 60
  # 等待 SQL Server 就绪并初始化 dbharbor 数据库与登录账号（CHECK_POLICY = OFF 以复用共享测试密码）
  local mssql_ready=0
  for _ in $(seq 1 90); do
    if MSSQL_EXEC_PASSWORD="$MSSQL_SA_PASSWORD" python3 "$ROOT/scripts/mssql-exec.py" \
      --host 127.0.0.1 --port "$MSSQL_PORT" --user sa --database master --sql "SELECT 1" >/dev/null 2>&1; then
      mssql_ready=1
      break
    fi
    sleep 1
  done
  if [ "$mssql_ready" -ne 1 ]; then
    log "$MSSQL_CONTAINER 在 90 秒内没有就绪"
    docker logs --tail 30 "$MSSQL_CONTAINER" >&2 || true
    exit 1
  fi
  MSSQL_EXEC_PASSWORD="$MSSQL_SA_PASSWORD" python3 "$ROOT/scripts/mssql-exec.py" \
    --host 127.0.0.1 --port "$MSSQL_PORT" --user sa --database master --sql "
IF DB_ID(N'dbharbor') IS NULL
  CREATE DATABASE [dbharbor];
IF NOT EXISTS (SELECT 1 FROM sys.server_principals WHERE name = N'$DB_USER')
  CREATE LOGIN [$DB_USER] WITH PASSWORD = N'$DB_PASSWORD', CHECK_POLICY = OFF, CHECK_EXPIRATION = OFF, DEFAULT_DATABASE = [dbharbor];
GRANT VIEW SERVER STATE TO [$DB_USER];
" >/dev/null
  MSSQL_EXEC_PASSWORD="$MSSQL_SA_PASSWORD" python3 "$ROOT/scripts/mssql-exec.py" \
    --host 127.0.0.1 --port "$MSSQL_PORT" --user sa --database dbharbor --sql "
IF NOT EXISTS (SELECT 1 FROM sys.database_principals WHERE name = N'$DB_USER')
  CREATE USER [$DB_USER] FOR LOGIN [$DB_USER] WITH DEFAULT_SCHEMA = [dbo];
ALTER ROLE [db_owner] ADD MEMBER [$DB_USER];
" >/dev/null
  wait_for "$SSHD_JUMP" '/usr/sbin/sshd -T >/dev/null 2>&1' 30
  wait_for "$SSHD_INNER" '/usr/sbin/sshd -T >/dev/null 2>&1' 30
  # 打印连接信息给人看。密码不进日志（CI 的日志也算）：带 PASSWORD / PASSPHRASE 的行只显示"已设置"
  export_fixtures | sed -E 's/((PASSWORD|PASSPHRASE)=).*/\1<已设置>/'
}

export_fixtures() {
  local jump inner
  jump="$(fingerprint_of "$SSHD_JUMP")"
  inner="$(fingerprint_of "$SSHD_INNER")"
  # 每一行都带 export：这些输出会被 eval（run）或 source，不带 export 就只是当前 shell 的变量，
  # 子进程里的 cargo test 看不到夹具，集成测试会被悄悄跳过却全部显示通过
  cat <<ENV
export DBHARBOR_TEST_FIXTURE_DIR='$STATE'
# 由脚本带着夹具跑测试时，缺了夹具必须报失败而不是跳过
export DBHARBOR_TEST_REQUIRED=1
export DBHARBOR_TEST_MYSQL_HOST=127.0.0.1 DBHARBOR_TEST_MYSQL_PORT=$MYSQL_PORT
export DBHARBOR_TEST_POSTGRES_HOST=127.0.0.1 DBHARBOR_TEST_POSTGRES_PORT=$POSTGRES_PORT
export DBHARBOR_TEST_REDIS_HOST=127.0.0.1 DBHARBOR_TEST_REDIS_PORT=$REDIS_PORT DBHARBOR_TEST_REDIS_TLS_PORT=$REDIS_TLS_PORT
export DBHARBOR_TEST_MONGO_HOST=127.0.0.1 DBHARBOR_TEST_MONGO_PORT=$MONGO_PORT
export DBHARBOR_TEST_MSSQL_HOST=127.0.0.1 DBHARBOR_TEST_MSSQL_PORT=$MSSQL_PORT
export DBHARBOR_TEST_DB_USER=$DB_USER DBHARBOR_TEST_DB_NAME=dbharbor
export DBHARBOR_TEST_DB_PASSWORD=$DB_PASSWORD
export DBHARBOR_TEST_SSH_JUMP_HOST=127.0.0.1 DBHARBOR_TEST_SSH_JUMP_PORT=$SSHD_JUMP_PORT
export DBHARBOR_TEST_SSH_JUMP_FINGERPRINT='$jump'
export DBHARBOR_TEST_SSH_INNER_HOST=$SSHD_INNER DBHARBOR_TEST_SSH_INNER_PORT=22
export DBHARBOR_TEST_SSH_INNER_FINGERPRINT='$inner'
export DBHARBOR_TEST_SSH_USER=$SSH_USER
export DBHARBOR_TEST_SSH_PASSWORD=$SSH_PASSWORD
export DBHARBOR_TEST_SSH_KEY='$STATE/ssh/id_ed25519'
export DBHARBOR_TEST_SSH_KEY_PASSPHRASE='$SSH_KEY_PASSPHRASE'
export DBHARBOR_TEST_MYSQL_INNER_HOST=$MYSQL_CONTAINER DBHARBOR_TEST_POSTGRES_INNER_HOST=$POSTGRES_CONTAINER DBHARBOR_TEST_REDIS_INNER_HOST=$REDIS_CONTAINER DBHARBOR_TEST_MONGO_INNER_HOST=$MONGO_CONTAINER DBHARBOR_TEST_MSSQL_INNER_HOST=$MSSQL_CONTAINER
export DBHARBOR_TEST_CA='$CERTS/ca.pem' DBHARBOR_TEST_WRONG_CA='$CERTS/wrong-ca.pem'
ENV
  # MariaDB 是可选夹具：容器在跑才导出它的变量（`run` / `env` 时容器可能早于这一轮就起来了，
  # 所以看容器，不看启动这一轮有没有拉到镜像）
  if running "$MARIADB_CONTAINER"; then
    cat <<ENV
export DBHARBOR_TEST_MARIADB_HOST=127.0.0.1 DBHARBOR_TEST_MARIADB_PORT=$MARIADB_PORT DBHARBOR_TEST_MARIADB_INNER_HOST=$MARIADB_CONTAINER
ENV
  fi
}

load_env() {
  # shellcheck disable=SC1090
  eval "$(export_fixtures)"
  # 自检：变量必须真的到了子进程里。少了这一步，上面那种"看起来在跑、其实全跳过"的情况不会被发现
  if ! bash -c ': "${DBHARBOR_TEST_MYSQL_PORT:?}" && : "${DBHARBOR_TEST_REDIS_PORT:?}" && : "${DBHARBOR_TEST_MONGO_PORT:?}" && : "${DBHARBOR_TEST_MSSQL_PORT:?}"' >/dev/null 2>&1; then
    log "夹具的环境变量没有导出给子进程"
    exit 1
  fi
}

down() {
  docker rm -f "$MYSQL_CONTAINER" "$POSTGRES_CONTAINER" "$MARIADB_CONTAINER" "$REDIS_CONTAINER" "$MONGO_CONTAINER" "$MSSQL_CONTAINER" "$SSHD_JUMP" "$SSHD_INNER" >/dev/null 2>&1 || true
  docker network rm "$NETWORK_FRONT" "$NETWORK_BACK" >/dev/null 2>&1 || true
  rm -rf "$STATE"
  log "已删除夹具容器、网络与证书"
}

case "${1:-}" in
  up) up ;;
  run)
    if ! running "$MYSQL_CONTAINER" || ! running "$POSTGRES_CONTAINER" || ! running "$REDIS_CONTAINER" || ! running "$MONGO_CONTAINER" || ! running "$MSSQL_CONTAINER" || ! running "$SSHD_JUMP" || ! running "$SSHD_INNER"; then up; fi
    load_env
    shift
    # PostgreSQL 全库快照评估会枚举其他用例的 schema。并行清理会让枚举出的表在读取前消失。
    # 只对默认的共享夹具测试串行执行，显式命令和普通 cargo test 保持原样。
    if [ "$#" -eq 0 ]; then
      (cd "$ROOT/src-tauri" && RUST_TEST_THREADS="${RUST_TEST_THREADS:-1}" cargo test)
    else
      "$@"
    fi
    ;;
  down) down ;;
  env)
    if ! running "$MYSQL_CONTAINER" || ! running "$REDIS_CONTAINER" || ! running "$MONGO_CONTAINER" || ! running "$MSSQL_CONTAINER"; then log "夹具没有全部启动，先运行 up"; exit 1; fi
    export_fixtures
    ;;
  *)
    sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'
    exit 1
    ;;
esac
