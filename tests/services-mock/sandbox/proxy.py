#!/usr/bin/env python3
"""Allowlist CONNECT proxy on a unix socket: the only way out of a trial container.

usage: proxy.py SOCKET HOST[,HOST...]
Only `CONNECT host:443` to an exact allowed host is served; everything else gets 403.
"""
import asyncio, ipaddress, os, socket, sys

# The only hosts this proxy will ever reach, whatever it is given (sandbox.rs has the same list).
MODEL_HOSTS = {"api.anthropic.com", "api.openai.com", "chatgpt.com"}
sock = sys.argv[1]
allow = MODEL_HOSTS & {h.strip().lower() for h in sys.argv[2].split(",") if h.strip()}


async def pipe(r, w):
    try:
        while data := await r.read(65536):
            w.write(data)
            await w.drain()
    except Exception:
        pass
    finally:
        w.close()


async def handle(r, w):
    try:
        head = await asyncio.wait_for(r.readuntil(b"\r\n\r\n"), 10)
        parts = head.split(b"\r\n", 1)[0].decode("latin1").split()
        ok = len(parts) == 3 and parts[0] == "CONNECT"
        host, _, port = parts[1].rpartition(":") if ok else ("", "", "")
        if not (ok and port == "443" and host.lower() in allow):
            w.write(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n")
            await w.drain()
            w.close()
            return
        # Resolve once, refuse non-public addresses, connect to the address that was checked.
        infos = await asyncio.get_running_loop().getaddrinfo(host, 443, type=socket.SOCK_STREAM)
        addr = infos[0][4][0]
        if not ipaddress.ip_address(addr).is_global:
            raise ValueError("not a public address")
        ur, uw = await asyncio.wait_for(asyncio.open_connection(addr, 443), 10)
        w.write(b"HTTP/1.1 200 Connection established\r\n\r\n")
        await w.drain()
        await asyncio.gather(pipe(r, uw), pipe(ur, w))
    except Exception:
        w.close()


async def main():
    if os.path.exists(sock):
        os.unlink(sock)
    server = await asyncio.start_unix_server(handle, sock)
    os.chmod(sock, 0o666)
    async with server:
        await server.serve_forever()


asyncio.run(main())
