#!/usr/bin/env node
// bcm_login.mjs — bcm-viewer-cli 的外置浏览器登录脚本（Node.js + Playwright）。
//
// 内嵌于 viewer-cli crate（include_str!），运行时由 bcm-viewer-cli 落位到配置
// 目录，经 portable-pty 拉起（isatty=true，进度实时可见）。开发时可用
// BCM_LOGIN_SCRIPT 指向本文件覆盖。流程：
//   1. 打开编程猫登录页（BCM_LOGIN_URL 可覆盖，默认 shequ.codemao.cn）；
//   2. 轮询 Cookie，检测到 authorization（编程猫登录 JWT）即判定登录成功；
//   3. 刷新页面并连续采样 Cookie 签名，连续多次一致视为稳定；
//   4. 全量 Cookie 以 JSON 输出到 stdout（哨兵包裹，日志全走 stderr）。
//
// 输出协议（stdout）：
//   ---BCM_COOKIES_BEGIN---
//   {"cookies":[{"name","value","domain",...}], "page_url":"..."}
//   ---BCM_COOKIES_END---
// bcm-viewer-cli 解析哨兵段 JSON，去重、AES-GCM 加密后写入 SQLite。

import { createRequire } from 'node:module';

const LOGIN_URL = process.env.BCM_LOGIN_URL || 'https://shequ.codemao.cn/';
const ACCESS_COOKIE = 'authorization';
const STABLE_NEED = 3;        // 连续 N 次签名一致才算稳定
const STABLE_INTERVAL_MS = 400;
const LOGIN_WAIT_S = 300;     // 等人工登录的最长秒数

const BEGIN = '---BCM_COOKIES_BEGIN---';
const END = '---BCM_COOKIES_END---';

function log(msg) {
  process.stderr.write(msg + '\n');
}

function cookieSig(cookies) {
  return cookies
    .map(c => `${c.domain || ''}::${c.name}=${c.value}`)
    .sort()
    .join('|');
}

function findLoginCookie(cookies) {
  return cookies.find(c => c.name === ACCESS_COOKIE && c.value);
}

async function loadPlaywright() {
  // 优先本进程 node_modules，其次常见全局位置；都失败给出安装指引
  const candidates = [
    'playwright',
    '/home/yin/bcm-openai-server/node_modules/playwright',
  ];
  for (const spec of candidates) {
    try {
      const require = createRequire(import.meta.url);
      return require(spec);
    } catch { /* try next */ }
  }
  log('[bcm-login] 缺少 playwright。安装命令：\n  npm i -g playwright\n  npx playwright install chromium');
  process.exit(2);
}

// 发现可用的 chromium 可执行文件：playwright 版本与已缓存浏览器版本可能不匹配
// （如 playwright 1.55 期望 chromium-1187，但本机只有 1248/1259），导致
// "Executable doesn't exist" 启动失败。按优先级探测：
//   1. BCM_CHROME_PATH 环境变量（显式指定，最高优先）
//   2. 系统 Chrome/Chromium（command -v google-chrome / chromium / chromium-browser）
//   3. ~/.cache/ms-playwright/chromium-* 里版本号最大的（含 chrome-linux64/chrome
//      与 chrome-linux/chrome 两种目录结构）
function findChromium() {
  const req = createRequire(import.meta.url);
  const fs = req('node:fs');
  const path = req('node:path');
  const { execSync } = req('node:child_process');

  // 1) 显式环境变量
  if (process.env.BCM_CHROME_PATH) {
    const p = process.env.BCM_CHROME_PATH;
    if (fs.existsSync(p)) return p;
    log(`[bcm-login] BCM_CHROME_PATH 指向的文件不存在: ${p}（忽略，继续自动发现）`);
  }

  // 2) 系统浏览器
  for (const cmd of ['google-chrome', 'google-chrome-stable', 'chromium', 'chromium-browser']) {
    try {
      const out = execSync(`command -v ${cmd}`, { stdio: ['ignore', 'pipe', 'ignore'] }).toString().trim();
      if (out && fs.existsSync(out)) return out;
    } catch { /* not found */ }
  }

  // 3) playwright 缓存目录：取版本号最大的 chromium-*
  const cacheRoot = path.join(process.env.HOME || '~', '.cache', 'ms-playwright');
  try {
    const entries = fs.readdirSync(cacheRoot)
      .filter(n => /^chromium-\d+$/.test(n))
      .sort((a, b) => parseInt(b.split('-')[1]) - parseInt(a.split('-')[1]));
    for (const name of entries) {
      for (const rel of ['chrome-linux64/chrome', 'chrome-linux/chrome']) {
        const p = path.join(cacheRoot, name, rel);
        if (fs.existsSync(p)) return p;
      }
    }
  } catch { /* cache dir missing */ }

  return null;
}

async function main() {
  const { chromium } = await loadPlaywright();
  // playwright 版本可能与缓存浏览器版本不匹配，显式指定可执行文件路径兜底
  const chromePath = findChromium();
  const launchOpts = { headless: false };
  if (chromePath) {
    launchOpts.executablePath = chromePath;
    log(`[bcm-login] 使用 chromium: ${chromePath}`);
  } else {
    log('[bcm-login] 未找到可用 chromium，尝试 playwright 默认路径（可能失败）');
  }
  log(`[bcm-login] 打开登录页: ${LOGIN_URL}`);
  const browser = await chromium.launch(launchOpts);
  const context = await browser.newContext();
  const page = await context.newPage();
  await page.goto(LOGIN_URL, { waitUntil: 'domcontentloaded', timeout: 60000 });
  log('[bcm-login] 请在弹出的浏览器里完成登录（扫码/账号），最长等待 ' + LOGIN_WAIT_S + 's ...');

  // 轮询等待登录成功
  const deadline = Date.now() + LOGIN_WAIT_S * 1000;
  let cookies = [];
  while (Date.now() < deadline) {
    cookies = await context.cookies();
    if (findLoginCookie(cookies)) break;
    await new Promise(r => setTimeout(r, 800));
  }
  if (!findLoginCookie(cookies)) {
    log('[bcm-login] 超时未检测到 ' + ACCESS_COOKIE + ' Cookie，退出');
    await browser.close();
    process.exit(3);
  }
  log('[bcm-login] 检测到 ' + ACCESS_COOKIE + '，刷新页面并采样稳定签名 ...');

  // 刷新 + 连续采样稳定签名
  await page.reload({ waitUntil: 'domcontentloaded', timeout: 30000 }).catch(() => {});
  let sig = '', stable = 0, latest = cookies;
  const stableDeadline = Date.now() + 30000;
  while (Date.now() < stableDeadline) {
    await new Promise(r => setTimeout(r, STABLE_INTERVAL_MS));
    latest = await context.cookies();
    const cur = cookieSig(latest);
    if (cur === sig) { stable++; } else { stable = 1; sig = cur; }
    if (stable >= STABLE_NEED) break;
  }
  cookies = latest;

  const out = {
    cookies: cookies.map(c => ({
      name: c.name, value: c.value, domain: c.domain, path: c.path,
      expires: c.expires, httpOnly: c.httpOnly, secure: c.secure,
      sameSite: c.sameSite,
    })),
    page_url: page.url(),
  };
  process.stdout.write(BEGIN + '\n');
  process.stdout.write(JSON.stringify(out) + '\n');
  process.stdout.write(END + '\n');
  log(`[bcm-login] 完成：共输出 ${out.cookies.length} 条 Cookie。`);
  await browser.close();
  process.exit(0);
}

main().catch(e => {
  log('[bcm-login] 异常: ' + (e && e.message ? e.message : String(e)));
  process.exit(1);
});
