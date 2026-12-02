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
//
// 两个容易踩的点：
//   1. stdin 收到 EOF 时**不能**立刻关 socket。git 的请求-响应模式里，
//      客户端发完请求就 EOF，此时服务器还没回数据；提前 half-close 会让
//      部分代理直接拆掉隧道，表现为 "Connection closed by UNKNOWN port 65535"。
//   2. stdout 写入有背压。一次 push 可能几 MB，不处理会让缓冲区无限涨。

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

sock.setNoDelay(true);

let handshaken = false;
let pending = Buffer.alloc(0);
const MAX_HEADER = 8192;

// stdout 写满时暂停读 socket，腾出空间后再恢复
function forward(chunk) {
  if (!process.stdout.write(chunk)) {
    sock.pause();
  }
}
process.stdout.on('drain', () => sock.resume());
process.stdout.on('error', () => process.exit(0));

sock.on('data', (chunk) => {
  if (handshaken) {
    forward(chunk);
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
  pending = Buffer.alloc(0);
  if (rest.length) forward(rest);
});

sock.on('error', (err) => {
  process.stderr.write(`proxy error: ${err.message}\n`);
  process.exit(1);
});

sock.on('end', () => {
  // 服务器发完了，把 stdout 也关掉，让 ssh 知道流结束
  process.stdout.end();
});

sock.on('close', () => {
  // 等 stdout flush 完再退出，否则最后几 KB 会丢
  process.stdout.end(() => process.exit(0));
});

process.stdin.on('data', (d) => {
  if (!sock.write(d)) {
    process.stdin.pause();
  }
});
sock.on('drain', () => process.stdin.resume());

process.stdin.on('end', () => {
  // 不关闭 socket：ssh 关闭 stdin 后通常还在等服务器响应。
  // 真正的结束由 socket 自己决定（见上面的 'end' / 'close'）。
});

process.stdin.on('error', () => process.exit(0));
