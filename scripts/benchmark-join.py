#!/usr/bin/env python3
"""在一次性本机数据库验证跨库/跨表查询导出。使用本机已有镜像，不访问应用连接。"""
import argparse
import os
from pathlib import Path
import secrets
import subprocess
import time

ROOT = Path(__file__).resolve().parents[1]
POSTGRES = """
CREATE ROLE reader LOGIN PASSWORD '{password}';
CREATE TABLE public.dim(id integer PRIMARY KEY, label text NOT NULL);
INSERT INTO public.dim SELECT i, 'item-'||lpad(i::text,5,'0') FROM generate_series(1,10000) i;
CREATE TABLE public.fact(id integer PRIMARY KEY,k integer NOT NULL);
INSERT INTO public.fact SELECT i,(i*17)%10000+1 FROM generate_series(1,1020000) i;
ANALYZE public.dim;
ANALYZE public.fact;
CREATE VIEW public.v_all AS SELECT f.id,f.k,d.label FROM public.fact f JOIN public.dim d ON f.k=d.id;
GRANT SELECT ON ALL TABLES IN SCHEMA public TO reader;
"""
MYSQL = """
CREATE DATABASE factdb;
CREATE DATABASE dimdb;
CREATE USER 'reader'@'%' IDENTIFIED BY '{password}';
GRANT SELECT, SHOW VIEW ON factdb.* TO 'reader'@'%';
GRANT SELECT, SHOW VIEW ON dimdb.* TO 'reader'@'%';
CREATE TABLE dimdb.dim(id INT PRIMARY KEY, label VARCHAR(24) NOT NULL);
SET SESSION cte_max_recursion_depth=10001;
INSERT INTO dimdb.dim WITH RECURSIVE x(i) AS
  (SELECT 1 UNION ALL SELECT i+1 FROM x WHERE i<10000)
  SELECT i, CONCAT('item-',LPAD(i,5,'0')) FROM x;
CREATE TABLE factdb.fact(id INT PRIMARY KEY, k INT NOT NULL);
INSERT INTO factdb.fact SELECT (a.id-1)*10000+b.id,MOD(b.id*17,10000)+1
  FROM dimdb.dim a STRAIGHT_JOIN dimdb.dim b WHERE a.id<=102;
CREATE VIEW factdb.v_all AS SELECT f.id,f.k,d.label FROM factdb.fact f JOIN dimdb.dim d ON f.k=d.id;
"""


def docker(*args, **kwargs):
    return subprocess.check_output(["docker", *args], text=True, **kwargs).strip()


def run(engine, cargo):
    password = secrets.token_hex(18)
    if engine == "pg":
        port = 5432
        key = "POSTGRES_PASSWORD"
        opts = ["-e", "POSTGRES_DB=factdb", "postgres:16-alpine"]
        client = ["psql", "-X", "-v", "ON_ERROR_STOP=1", "-U", "postgres", "-d", "factdb", "-At"]
    else:
        port = 3306
        key = "MYSQL_ROOT_PASSWORD"
        opts = ["mysql:8.0", "--skip-log-bin", "--innodb-buffer-pool-size=128M"]
        client = ["sh", "-c", 'MYSQL_PWD="$MYSQL_ROOT_PASSWORD" exec mysql -uroot -NB']
    cid = docker("run", "--rm", "--pull=never", "-d", "-p", f"127.0.0.1::{port}",
                 "-e", key, *opts, env={**os.environ, key: secrets.token_hex(18)})
    try:
        mapped = docker("port", cid, f"{port}/tcp").split(":")[-1]
        for _ in range(90):
            try:
                if engine == "pg" or docker("exec", cid, "cat", "/proc/1/comm") == "mysqld":
                    if docker("exec", "-i", cid, *client, input="SELECT 1;",
                              stderr=subprocess.DEVNULL) == "1":
                        break
            except subprocess.CalledProcessError:
                pass
            time.sleep(1)
        else:
            raise RuntimeError(f"{engine} 启动超时")
        docker("exec", "-i", cid, *client,
               input=(POSTGRES if engine == "pg" else MYSQL).format(password=password))
        subprocess.run([*cargo, "isolated_server_join_csv", "--", "--ignored", "--nocapture"],
                       cwd=ROOT, check=True, env={**os.environ, "DBHARBOR_BENCH_ENGINE": engine,
                                               "DBHARBOR_BENCH_PORT": mapped,
                                               "DBHARBOR_BENCH_PASSWORD": password})
    finally:
        docker("stop", "--time", "8", cid)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    command = ["cargo", "test", "--locked", "--lib", "--manifest-path", "src-tauri/Cargo.toml"]
    if args.release:
        command.append("--release")
    subprocess.run([*command, "--no-run"], check=True, cwd=ROOT)
    for database in ("pg", "mysql"):
        run(database, command)
