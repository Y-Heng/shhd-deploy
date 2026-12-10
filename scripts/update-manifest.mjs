import { readFileSync, writeFileSync } from 'node:fs'
import { basename, dirname, join } from 'node:path'

const args = process.argv.slice(2)
if (!args.length || args.length % 2 !== 0) {
  throw new Error('用法：npm run update:manifest -- <平台> <签名安装包路径> [<平台> <签名安装包路径> ...]')
}

const version = JSON.parse(readFileSync(new URL('../package.json', import.meta.url))).version
const [release] = JSON.parse(readFileSync(new URL('../src/releaseNotes.json', import.meta.url)))
if (release.version !== version) throw new Error('最新更新摘要的版本号必须与 package.json 一致')

const platforms = {}
const releaseUrl = `https://github.com/Y-Heng/shhd-deploy/releases/download/v${version}`
for (let i = 0; i < args.length; i += 2) {
  const [platform, artifact] = args.slice(i, i + 2)
  if (!/^(windows|darwin|linux)-(x86_64|aarch64|i686|armv7)$/.test(platform) || Object.hasOwn(platforms, platform)) {
    throw new Error(`无效或重复的平台：${platform}`)
  }
  const signature = readFileSync(`${artifact}.sig`, 'utf8').trim()
  if (!signature) throw new Error(`${artifact}.sig 缺少签名`)
  platforms[platform] = { signature, url: `${releaseUrl}/${encodeURIComponent(basename(artifact))}` }
}

const manifest = {
  version,
  notes: release.changes.map(({ kind, text }) => `${kind}：${text}`).join('\n'),
  platforms,
}
const output = join(dirname(args[1]), 'latest.json')
writeFileSync(output, `${JSON.stringify(manifest, null, 2)}\n`)
console.log(output)
