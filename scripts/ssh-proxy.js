#!/usr/bin/env node
// 把 HTTP CONNECT 代理包装成 SSH 的 ProxyCommand。
//
// SSH 不能直接用 HTTP 代理，但可以指定一个"能连到目标端口并把 stdin/stdout
// 双向转发"的程序。这个脚本就是干这个的。
//
// 用法（git 会自动传 %h %p）：
//   ssh -o ProxyCommand="node scripts/ssh-proxy.js %h %p"
//
// 代理地址默认 127.0.0.1:7890，可用 PROXY_HOST / PROXY_PORT 覆盖。

const net = require('net');

const [host, port] = process.argv.slice(2);
const proxyHost = process.env.PROXY_HOST || '127.0.0.1';
const proxyPort = Number(process.env.PROXY_PORT || 7890);

if (!host || !port) {
  process.stderr.write('usage: ssh-proxy.js <host> <port>\n');
  process.exit(1);
}

const sock = net.connect(proxyPort, proxyHost, () => {
  sock.write(`CONNECT ${host}:${port} HTTP/1.1\r\nHost: ${host}:${port}\r\n\r\n`);
});

let handshaken = false;
let pending = Buffer.alloc(0);
const MAX_HEADER = 8192;

sock.setNoDelay(true);

sock.on('data', (chunk) => {
  if (handshaken) {
    process.stdout.write(chunk);
    return;
  }

  pending = Buffer.concat([pending, chunk]);
  const end = pending.indexOf('\r\n\r\n');
  if (end === -1) {
    if (pending.length > MAX_HEADER) {
      process.stderr.write('proxy response header too large\n');
      process.exit(1);
    }
    return;
  }

  const head = pending.slice(0, end).toString('latin1');
  if (!/^HTTP\/1\.[01] 200/.test(head)) {
    process.stderr.write(`proxy CONNECT failed:\n${head}\n`);
    process.exit(1);
  }

  handshaken = true;
  const rest = pending.slice(end + 4); // 头部之后可能已经带了隧道数据
  if (rest.length) process.stdout.write(rest);
  pending = Buffer.alloc(0);
});

sock.on('error', (err) => {
  process.stderr.write(`proxy error: ${err.message}\n`);
  process.exit(1);
});

process.stdin.on('data', (d) => sock.write(d));
process.stdin.on('end', () => sock.end());
process.stdin.on('error', () => process.exit(0));
sock.on('close', () => process.exit(0));
