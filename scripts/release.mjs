import { execFileSync, spawnSync } from 'node:child_process'
import { readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { basename, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

process.chdir(fileURLToPath(new URL('..', import.meta.url)))

const repo = 'Y-Heng/shhd-deploy'
const platform = 'windows-x86_64'
const target = 'x86_64-pc-windows-msvc'
const ghEnv = { ...process.env, GH_HOST: 'github.com', GH_PROMPT_DISABLED: '1', NO_COLOR: '1' }
const readJson = (path) => JSON.parse(readFileSync(path, 'utf8'))
const ghArgs = (...args) => [...args, '--repo', repo]
const gh = (...args) => execFileSync('gh', ghArgs(...args), { env: ghEnv, encoding: 'utf8' }).trim()

function syncVersions(version, prepare) {
  // 只更新版本行，保留锁文件和配置的原始格式。
  const files = [
    ['package.json', /(^  "version": ")[^"\r\n]+/gm, 1],
    ['package-lock.json', /(^  "version": "|^    "": \{\r?\n      "name": "shhd-deploy",\r?\n      "version": ")[^"\r\n]+/gm, 2],
    ['src-tauri/tauri.conf.json', /(^  "version": ")[^"\r\n]+/gm, 1],
    ['src-tauri/Cargo.toml', /(^version = ")[^"\r\n]+/gm, 1],
    ['src-tauri/Cargo.lock', /(^name = "shhd-deploy"\r?\nversion = ")[^"\r\n]+/gm, 1],
  ]
  const updates = []
  for (const [path, pattern, count] of files) {
    const original = readFileSync(path, 'utf8')
    if ([...original.matchAll(pattern)].length !== count) throw new Error(`无法定位版本号：${path}`)
    const updated = original.replace(pattern, (_, prefix) => prefix + version)
    if (updated !== original) updates.push([path, updated])
  }
  if (!prepare && updates.length) throw new Error('版本号不一致，请先执行 npm run release:prepare')
  if (prepare) for (const [path, content] of updates) writeFileSync(path, content)
}

// Tauri 只警告密钥不匹配；发布前核对 minisign 公钥和签名头中的 8 字节密钥 ID。
function checkKey(signature) {
  const pubkey = readJson('src-tauri/tauri.conf.json').plugins.updater.pubkey
  const packet = (value) => Buffer.from(Buffer.from(value, 'base64').toString('utf8').split('\n')[1]?.trim() ?? '', 'base64')
  const key = packet(pubkey)
  const sig = packet(signature)
  if (key.length !== 42 || sig.length !== 74 || !key.subarray(2, 10).equals(sig.subarray(2, 10))) {
    throw new Error('更新签名无效或与应用内公钥不匹配')
  }
}

function checkRelease(tag, installer, expectedDraft) {
  const { assets, isDraft, url } = JSON.parse(gh('release', 'view', tag, '--json', 'assets,isDraft,url'))
  if (expectedDraft !== undefined && isDraft !== expectedDraft) throw new Error(`${tag} 的公开状态与请求不符`)
  for (const name of [installer, `${installer}.sig`, 'latest.json']) {
    if (!assets.some((asset) => asset.name === name && asset.state === 'uploaded' && asset.size > 0)) {
      throw new Error(`${tag} 缺少发布附件：${name}`)
    }
  }
  const manifest = JSON.parse(gh('release', 'download', tag, '--pattern', 'latest.json', '--output', '-'))
  const signature = gh('release', 'download', tag, '--pattern', `${installer}.sig`, '--output', '-')
  const update = manifest.platforms?.[platform]
  if (manifest.version !== tag.slice(1) || update?.url !== `https://github.com/${repo}/releases/download/${tag}/${installer}` || update.signature !== signature) {
    throw new Error(`${tag} 的 latest.json 与发布附件不一致`)
  }
  checkKey(signature)
  if (!isDraft && JSON.parse(gh('release', 'view', '--json', 'tagName')).tagName !== tag) {
    throw new Error(`${tag} 已公开，但不是 GitHub 最新发布`)
  }
  console.log(`${tag} 检查通过 · ${isDraft ? '草稿' : '最新发布'} · ${url}`)
}

function main(args) {
  const [mode] = args
  if (args.length > 1 || (mode && !['--prepare', '--check', '--publish'].includes(mode))) {
    throw new Error('用法：npm run release -- [--prepare|--check|--publish]')
  }
  const [release] = readJson('src/releaseNotes.json')
  const { version, changes } = release ?? {}
  if (typeof version !== 'string' || !/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.test(version) ||
      !Array.isArray(changes) || !changes.length || !changes.every((change) =>
        [change?.kind, change?.text].every((value) => typeof value === 'string' && value.trim()))) {
    throw new Error('请在 src/releaseNotes.json 首条填写 x.y.z 版本号和更新内容')
  }
  syncVersions(version, mode === '--prepare')
  if (mode === '--prepare') return console.log(`v${version} 版本号已同步`)

  const tag = `v${version}`
  const installer = `KurumiDeploy_${version}_x64-setup.exe`
  if (mode === '--check') return checkRelease(tag, installer)
  if (process.platform !== 'win32' || process.arch !== 'x64') throw new Error('发布需在 Windows x64 上运行')
  const key = process.env.TAURI_SIGNING_PRIVATE_KEY
  if (!key || !statSync(key, { throwIfNoEntry: false })?.isFile()) {
    throw new Error('请将 TAURI_SIGNING_PRIVATE_KEY 设为原更新签名私钥的文件路径')
  }

  const git = (...args) => execFileSync('git', args, { encoding: 'utf8' }).trim()
  if (git('status', '--porcelain')) throw new Error('请先提交发布改动，确保工作区干净')
  const commit = git('rev-parse', 'HEAD')
  const refs = git('ls-remote', `https://github.com/${repo}.git`, 'HEAD', `refs/tags/${tag}`).split(/\r?\n/)
  if (refs.some((line) => line.endsWith(`\trefs/tags/${tag}`))) throw new Error(`${tag} 标签已存在，不会覆盖`)
  if (!refs.includes(`${commit}\tHEAD`)) throw new Error('请先将当前提交推送到 GitHub 默认分支')
  const existing = spawnSync('gh', ghArgs('release', 'view', tag), { env: ghEnv, encoding: 'utf8' })
  if (existing.error) throw new Error('找不到 GitHub CLI；请安装 gh 并执行 gh auth login')
  if (existing.status === 0) throw new Error(`${tag} Release 已存在，不会覆盖；请执行 npm run release:check`)
  if (existing.stderr.trim() !== 'release not found') throw new Error(existing.stderr.trim() || '无法读取 GitHub Release')

  const targetDir = resolve(process.env.CARGO_TARGET_DIR || 'src-tauri/target')
  const bundleDir = join(targetDir, target, 'release', 'bundle', 'nsis')
  const artifact = join(bundleDir, installer)
  const manifest = join(bundleDir, 'latest.json')
  const assets = [artifact, `${artifact}.sig`, manifest]
  for (const path of assets) rmSync(path, { force: true })
  execFileSync(process.execPath, ['node_modules/@tauri-apps/cli/tauri.js', 'build', '--config', 'src-tauri/release.conf.json', '--target', target, '--ci', '--', '--locked'], {
    stdio: 'inherit',
    env: { ...process.env, CARGO_TARGET_DIR: targetDir, TAURI_SIGNING_PRIVATE_KEY: resolve(key) },
  })
  if (!statSync(artifact).size) throw new Error(`${basename(artifact)} 是空文件`)
  checkKey(readFileSync(`${artifact}.sig`, 'utf8').trim())
  execFileSync(process.execPath, ['scripts/update-manifest.mjs', platform, artifact], { stdio: 'inherit' })

  const notes = `## 最近更新\n\n${changes.map(({ kind, text }) => `- ${kind}：${text}`).join('\n')}`
  const draft = mode !== '--publish'
  execFileSync('gh', ghArgs('release', 'create', tag, ...assets, '--title', tag, '--notes-file', '-', '--target', commit, draft ? '--draft' : '--latest'), {
    env: ghEnv,
    input: notes,
  })
  checkRelease(tag, installer, draft)
}

try {
  main(process.argv.slice(2))
} catch (error) {
  console.error(`发布失败：${error.message}`)
  process.exitCode = 1
}
