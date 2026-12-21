#!/usr/bin/env python3
"""零外部依赖的精简 TDS 7.3 客户端，专供 DBHarbor 夹具初始化与冒烟脚本独立核对 SQL Server。

仅使用 Python 标准库（socket / struct / json），不与 Rust 的 tiberius 驱动共享任何代码。
连接参数中的密码推荐通过环境变量 `MSSQL_EXEC_PASSWORD` 传入，避免出现在进程命令行里。
"""

from __future__ import annotations

import argparse
import json
import os
import socket
import struct
import sys


PKT_SQL_BATCH = 0x01
PKT_REPLY = 0x04
PKT_LOGIN7 = 0x10
PKT_PRELOGIN = 0x12

STATUS_EOM = 0x01

ENCRYPT_OFF = 0x00
ENCRYPT_ON = 0x01
ENCRYPT_NOT_SUP = 0x02
ENCRYPT_REQ = 0x03


def _send_tds(sock: socket.socket, pkt_type: int, payload: bytes, packet_size: int = 4096) -> None:
    max_body = packet_size - 8
    offset = 0
    pkt_id = 1
    total = len(payload)
    while True:
        chunk = payload[offset : offset + max_body]
        offset += len(chunk)
        status = STATUS_EOM if offset >= total else 0x00
        header = struct.pack(">BBHHBB", pkt_type, status, len(chunk) + 8, 0, pkt_id & 0xFF, 0)
        sock.sendall(header + chunk)
        pkt_id += 1
        if offset >= total:
            break


def _recv_exact(sock: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        part = sock.recv(n - len(buf))
        if not part:
            raise ConnectionError("TDS 连接被对端关闭")
        buf.extend(part)
    return bytes(buf)


def _recv_tds(sock: socket.socket) -> bytes:
    out = bytearray()
    while True:
        hdr = _recv_exact(sock, 8)
        _ptype, status, length, _spid, _pid, _win = struct.unpack(">BBHHBB", hdr)
        if length < 8:
            raise ValueError(f"非法 TDS 包长度: {length}")
        out.extend(_recv_exact(sock, length - 8))
        if status & STATUS_EOM:
            return bytes(out)


def _prelogin(sock: socket.socket) -> int:
    # Option headers: VERSION(0), ENCRYPTION(1), INSTOPT(2), THREADID(3), TERMINATOR(0xFF)
    # 4 options * 5 bytes + 1 terminator = 21 bytes
    opts_hdr = bytearray()
    opts_data = bytearray()
    base = 21

    def add_opt(tok: int, data: bytes) -> None:
        opts_hdr.extend(struct.pack(">BHH", tok, base + len(opts_data), len(data)))
        opts_data.extend(data)

    add_opt(0x00, struct.pack(">IBH", 0x09000000, 0, 0)[:6])  # version 6 bytes
    add_opt(0x01, bytes([ENCRYPT_NOT_SUP]))
    add_opt(0x02, b"\x00")
    add_opt(0x03, struct.pack("<I", 0))
    opts_hdr.append(0xFF)
    _send_tds(sock, PKT_PRELOGIN, bytes(opts_hdr + opts_data))
    reply = _recv_tds(sock)
    pos = 0
    server_enc = ENCRYPT_NOT_SUP
    while pos < len(reply):
        tok = reply[pos]
        if tok == 0xFF:
            break
        off, ln = struct.unpack_from(">HH", reply, pos + 1)
        if tok == 0x01 and ln >= 1 and off < len(reply):
            server_enc = reply[off]
        pos += 5
    return server_enc


def _obfuscate_password(password: str) -> bytes:
    raw = password.encode("utf-16-le")
    return bytes((((b << 4) & 0xFF) | (b >> 4)) ^ 0xA5 for b in raw)


def _login7(sock: socket.socket, host: str, user: str, password: str, database: str) -> bytes:
    # TDS 7.3B (0x730B0003) Login7 固定头 94 字节
    tds_version = 0x730B0003
    packet_size = 4096
    client_prog_ver = 0x07000000
    client_pid = os.getpid() & 0xFFFFFFFF
    connection_id = 0
    option_flags1 = 0xE0  # USE_DB_ON | INIT_DB_FATAL | SET_LANG_ON
    option_flags2 = 0x03  # INIT_LANG_FATAL | ODBC_ON
    type_flags = 0x00
    option_flags3 = 0x00
    client_tz = 0
    client_lcid = 0x00000409

    hostname_b = socket.gethostname()[:32].encode("utf-16-le")
    user_b = user.encode("utf-16-le")
    pass_b = _obfuscate_password(password)
    app_b = "DBHarbor-Tool".encode("utf-16-le")
    server_b = host.encode("utf-16-le")
    ctl_b = "mssql-exec".encode("utf-16-le")
    lang_b = b""
    db_b = database.encode("utf-16-le")

    var_offset = 94
    var_data = bytearray()

    def alloc(b: bytes) -> tuple[int, int]:
        off = var_offset + len(var_data)
        var_data.extend(b)
        return off, len(b) // 2

    ib_host, cch_host = alloc(hostname_b)
    ib_user, cch_user = alloc(user_b)
    ib_pass, cch_pass = alloc(pass_b)
    ib_app, cch_app = alloc(app_b)
    ib_srv, cch_srv = alloc(server_b)
    ib_ext, cch_ext = var_offset + len(var_data), 0
    ib_ctl, cch_ctl = alloc(ctl_b)
    ib_lang, cch_lang = alloc(lang_b)
    ib_db, cch_db = alloc(db_b)
    client_id = b"\x00" * 6
    ib_sspi, cb_sspi = var_offset + len(var_data), 0
    ib_atdb, cch_atdb = var_offset + len(var_data), 0
    ib_chpw, cch_chpw = var_offset + len(var_data), 0
    cb_sspi_long = 0

    total_len = var_offset + len(var_data)
    fixed = struct.pack(
        "<IIIIIIBBBBIIHHHHHHHHHHHHHHHHHH6sHHHHHHI",
        total_len,
        tds_version,
        packet_size,
        client_prog_ver,
        client_pid,
        connection_id,
        option_flags1,
        option_flags2,
        type_flags,
        option_flags3,
        client_tz,
        client_lcid,
        ib_host,
        cch_host,
        ib_user,
        cch_user,
        ib_pass,
        cch_pass,
        ib_app,
        cch_app,
        ib_srv,
        cch_srv,
        ib_ext,
        cch_ext,
        ib_ctl,
        cch_ctl,
        ib_lang,
        cch_lang,
        ib_db,
        cch_db,
        client_id,
        ib_sspi,
        cb_sspi,
        ib_atdb,
        cch_atdb,
        ib_chpw,
        cch_chpw,
        cb_sspi_long,
    )
    assert len(fixed) == 94, len(fixed)
    _send_tds(sock, PKT_LOGIN7, fixed + bytes(var_data))
    return _recv_tds(sock)


def _sql_batch(sock: socket.socket, sql: str) -> bytes:
    # ALL_HEADERS: TotalLength(4) = 22, HeaderLength(4) = 18, HeaderType(2) = 2 (TxnDesc),
    # TransactionDescriptor(8) = 0, OutstandingRequestCount(4) = 1
    all_headers = struct.pack("<IIHQI", 22, 18, 2, 0, 1)
    _send_tds(sock, PKT_SQL_BATCH, all_headers + sql.encode("utf-16-le"))
    return _recv_tds(sock)


def _read_b_varchar(data: bytes, pos: int) -> tuple[str, int]:
    ch = data[pos]
    pos += 1
    text = data[pos : pos + ch * 2].decode("utf-16-le", errors="replace")
    return text, pos + ch * 2


def _read_us_varchar(data: bytes, pos: int) -> tuple[str, int]:
    ch = struct.unpack_from("<H", data, pos)[0]
    pos += 2
    text = data[pos : pos + ch * 2].decode("utf-16-le", errors="replace")
    return text, pos + ch * 2


def _read_plp(data: bytes, pos: int) -> tuple[bytes | None, int]:
    total_len = struct.unpack_from("<Q", data, pos)[0]
    pos += 8
    if total_len == 0xFFFFFFFFFFFFFFFF:
        return None, pos
    chunks = bytearray()
    while True:
        chunk_len = struct.unpack_from("<I", data, pos)[0]
        pos += 4
        if chunk_len == 0:
            break
        chunks.extend(data[pos : pos + chunk_len])
        pos += chunk_len
    return bytes(chunks), pos


def _parse_tokens(data: bytes) -> tuple[list[str], list[list[object]], list[tuple[int, str]]]:
    pos = 0
    cols: list[tuple[str, int, int, bool]] = []  # (name, type_id, max_len, is_plp)
    rows: list[list[object]] = []
    errors: list[tuple[int, str]] = []

    while pos < len(data):
        tok = data[pos]
        pos += 1
        if tok == 0xAD:  # LOGINACK
            ln = struct.unpack_from("<H", data, pos)[0]
            pos += 2 + ln
        elif tok == 0xE3:  # ENVCHANGE
            ln = struct.unpack_from("<H", data, pos)[0]
            pos += 2 + ln
        elif tok == 0xAB:  # INFO
            ln = struct.unpack_from("<H", data, pos)[0]
            pos += 2 + ln
        elif tok == 0xA9:  # ORDER
            ln = struct.unpack_from("<H", data, pos)[0]
            pos += 2 + ln
        elif tok == 0xAA:  # ERROR
            ln = struct.unpack_from("<H", data, pos)[0]
            end = pos + 2 + ln
            p = pos + 2
            number = struct.unpack_from("<I", data, p)[0]
            p += 6  # number(4) + state(1) + class(1)
            msg, _ = _read_us_varchar(data, p)
            errors.append((number, msg))
            pos = end
        elif tok in (0xFD, 0xFE, 0xFF):  # DONE / DONEPROC / DONEINPROC (TDS 7.2+: 12 bytes)
            pos += 12
        elif tok == 0x81:  # COLMETADATA
            count = struct.unpack_from("<H", data, pos)[0]
            pos += 2
            cols = []
            if count == 0xFFFF:
                continue
            for _ in range(count):
                pos += 6  # userType(4) + flags(2)
                type_id = data[pos]
                pos += 1
                max_len = 0
                is_plp = False
                if type_id in (0x26, 0x68, 0x6D, 0x6F):  # INTN / BITN / FLTN / DATETIMEN
                    max_len = data[pos]
                    pos += 1
                elif type_id in (0x30, 0x34, 0x38, 0x7F, 0x32, 0x3B, 0x3E):  # fixed len
                    max_len = {0x30: 1, 0x32: 1, 0x34: 2, 0x38: 4, 0x3B: 4, 0x3E: 8, 0x7F: 8}[
                        type_id
                    ]
                elif type_id in (0xE7, 0xEF, 0xA7, 0xAF):  # NVARCHAR/NCHAR/VARCHAR/CHAR
                    max_len = struct.unpack_from("<H", data, pos)[0]
                    pos += 2 + 5  # max_len(2) + collation(5)
                    is_plp = max_len == 0xFFFF
                elif type_id in (0xA5, 0xAD):  # BIGVARBINARY / BIGBINARY
                    max_len = struct.unpack_from("<H", data, pos)[0]
                    pos += 2
                    is_plp = max_len == 0xFFFF
                elif type_id in (0x6A, 0x6C):  # DECIMALN / NUMERICN
                    max_len = data[pos]
                    pos += 3  # len + prec + scale
                elif type_id == 0x24:  # GUID
                    max_len = data[pos]
                    pos += 1
                else:
                    raise NotImplementedError(f"暂未实现 TDS 列类型 0x{type_id:02x}")
                name, pos = _read_b_varchar(data, pos)
                cols.append((name, type_id, max_len, is_plp))
        elif tok in (0xD1, 0xD2):  # ROW / NBCROW (TDS 7.3 Null-Bitmap Compressed Row)
            null_bitmap: bytes | None = None
            if tok == 0xD2:
                bm_len = (len(cols) + 7) // 8
                null_bitmap = data[pos : pos + bm_len]
                pos += bm_len
            row: list[object] = []
            for idx, (_name, type_id, max_len, is_plp) in enumerate(cols):
                if null_bitmap is not None and (null_bitmap[idx // 8] & (1 << (idx % 8))):
                    row.append(None)
                    continue
                if type_id == 0x26:  # INTN
                    ln = data[pos]
                    pos += 1
                    if ln == 0:
                        row.append(None)
                    elif ln == 1:
                        row.append(data[pos])
                    elif ln == 2:
                        row.append(struct.unpack_from("<h", data, pos)[0])
                    elif ln == 4:
                        row.append(struct.unpack_from("<i", data, pos)[0])
                    elif ln == 8:
                        row.append(struct.unpack_from("<q", data, pos)[0])
                    pos += ln
                elif type_id == 0x38:
                    row.append(struct.unpack_from("<i", data, pos)[0])
                    pos += 4
                elif type_id == 0x7F:
                    row.append(struct.unpack_from("<q", data, pos)[0])
                    pos += 8
                elif type_id == 0x34:
                    row.append(struct.unpack_from("<h", data, pos)[0])
                    pos += 2
                elif type_id in (0x30, 0x32):
                    row.append(data[pos])
                    pos += 1
                elif type_id == 0x68:  # BITN
                    ln = data[pos]
                    pos += 1
                    row.append(None if ln == 0 else bool(data[pos]))
                    pos += ln
                elif type_id in (0xE7, 0xEF):  # NVARCHAR / NCHAR
                    if is_plp:
                        raw, pos = _read_plp(data, pos)
                        row.append(None if raw is None else raw.decode("utf-16-le", errors="replace"))
                    else:
                        ln = struct.unpack_from("<H", data, pos)[0]
                        pos += 2
                        if ln == 0xFFFF:
                            row.append(None)
                        else:
                            row.append(data[pos : pos + ln].decode("utf-16-le", errors="replace"))
                            pos += ln
                elif type_id in (0xA7, 0xAF):  # VARCHAR / CHAR
                    if is_plp:
                        raw, pos = _read_plp(data, pos)
                        row.append(None if raw is None else raw.decode("utf-8", errors="replace"))
                    else:
                        ln = struct.unpack_from("<H", data, pos)[0]
                        pos += 2
                        if ln == 0xFFFF:
                            row.append(None)
                        else:
                            row.append(data[pos : pos + ln].decode("utf-8", errors="replace"))
                            pos += ln
                elif type_id in (0xA5, 0xAD):  # VARBINARY / BINARY
                    if is_plp:
                        raw, pos = _read_plp(data, pos)
                        row.append(None if raw is None else raw.hex())
                    else:
                        ln = struct.unpack_from("<H", data, pos)[0]
                        pos += 2
                        if ln == 0xFFFF:
                            row.append(None)
                        else:
                            row.append(data[pos : pos + ln].hex())
                            pos += ln
                else:
                    raise NotImplementedError(f"暂未实现 TDS 行解码类型 0x{type_id:02x}")
            rows.append(row)
        else:
            raise NotImplementedError(f"暂未实现 TDS 响应 token 0x{tok:02x} @ {pos - 1}")
    return [c[0] for c in cols], rows, errors


def exec_sql(
    host: str,
    port: int,
    user: str,
    password: str,
    database: str,
    sql: str,
    timeout: float = 10.0,
) -> tuple[list[str], list[list[object]]]:
    with socket.create_connection((host, port), timeout=timeout) as sock:
        sock.settimeout(timeout)
        enc = _prelogin(sock)
        if enc in (ENCRYPT_ON, ENCRYPT_REQ):
            raise RuntimeError("服务器强制要求 TLS，当前精简脚本仅用于本机未强制加密夹具端口")
        login_reply = _login7(sock, host, user, password, database)
        _, _, login_errs = _parse_tokens(login_reply)
        if login_errs:
            raise RuntimeError(f"登录失败: {login_errs}")
        batch_reply = _sql_batch(sock, sql)
        cols, rows, errs = _parse_tokens(batch_reply)
        if errs:
            raise RuntimeError(f"SQL 执行失败: {errs}")
        return cols, rows


def main() -> int:
    parser = argparse.ArgumentParser(description="精简 TDS 7.3 SQL 执行器")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=14330)
    parser.add_argument("--user", required=True)
    parser.add_argument("--password", default=None)
    parser.add_argument("--database", default="master")
    parser.add_argument("--sql", default=None)
    parser.add_argument("--timeout", type=float, default=10.0)
    parser.add_argument("--json", action="store_true", dest="as_json")
    args = parser.parse_args()

    password = args.password if args.password is not None else os.environ.get("MSSQL_EXEC_PASSWORD", "")
    sql = args.sql if args.sql is not None else sys.stdin.read()
    try:
        cols, rows = exec_sql(args.host, args.port, args.user, password, args.database, sql, args.timeout)
    except Exception as exc:
        print(str(exc), file=sys.stderr)
        return 1

    if args.as_json:
        print(json.dumps({"columns": cols, "rows": rows}, ensure_ascii=False))
    else:
        for row in rows:
            print("\t".join("" if v is None else str(v) for v in row))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
