// counts.mjs OUT FILE... [--all]: what jest wrote for each test file, a line each; with --all, the sums.
import { readFileSync } from 'node:fs'

const [out, ...rest] = process.argv.slice(2)
const all = rest.includes('--all')
const sum = { passed: 0, failed: 0, skipped: 0, files: 0, bad: [] }
for (const file of rest.filter((f) => f !== '--all')) {
  let result
  try {
    result = JSON.parse(readFileSync(`${out}/${file.replace(/^test\//, '').replaceAll('/', '_')}.json`, 'utf8'))
  } catch {
    sum.bad.push(`${file}: no result`)
    if (!all) console.log(`NONE   ${file}`)
    continue
  }
  const failed = result.testResults.flatMap((t) => t.assertionResults).filter((a) => a.status === 'failed')
  sum.files++
  sum.passed += result.numPassedTests
  sum.failed += result.numFailedTests
  sum.skipped += result.numPendingTests
  if (failed.length || !result.success) sum.bad.push(`${file}: ${failed.length} failed${failed.length ? '' : ' (the file itself)'}`)
  if (!all) {
    const seconds = Math.round((result.testResults[0].endTime - result.testResults[0].startTime) / 1000)
    console.log(`${failed.length || !result.success ? 'FAILED' : 'ok    '} ${file}  ${result.numPassedTests} passed, ${failed.length} failed, ${result.numPendingTests} skipped, ${seconds} s`)
    for (const a of failed.slice(0, 12)) console.log(`         ${a.fullName}\n           ${(a.failureMessages[0] ?? '').replace(/\u001b\[[0-9;]*m/g, '').split('\n').filter((l) => l.trim()).slice(0, 2).join(' ').slice(0, 260)}`)
    if (failed.length > 12) console.log(`         … and ${failed.length - 12} more: ${out}`)
  }
}
if (all) {
  console.log(`\n${sum.files} files: ${sum.passed} passed, ${sum.failed} failed, ${sum.skipped} skipped`)
  for (const line of sum.bad) console.log(`  ${line}`)
}
