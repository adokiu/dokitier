import test from 'node:test'
import assert from 'node:assert/strict'
import { formatRtt } from './rtt.js'

test('RTT keeps microsecond differences and marks absent probes', () => {
  assert.equal(formatRtt(0.127), '0.127 ms')
  assert.equal(formatRtt(0.128), '0.128 ms')
  assert.equal(formatRtt('12.001'), '12.001 ms')
  assert.equal(formatRtt(null), '-')
  assert.equal(formatRtt(undefined), '-')
})
