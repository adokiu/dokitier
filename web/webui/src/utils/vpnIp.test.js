import assert from 'node:assert/strict'
import test from 'node:test'
import { vpnIpSortKey } from './vpnIp.js'

test('VPN address ordering uses octets and expanded IPv6 groups, ignoring prefixes', () => {
  const ordered = [
    {},
    { v4: '10.0.0.2/24' },
    { v4: '10.0.0.10' },
    { v4: '10.0.1.1' },
    { v6full: 'fd00::2/64' },
    { v6full: 'fd00::10' },
    { v6full: 'fd00:1::1' },
  ]
  const keys = ordered.map(vpnIpSortKey)
  assert.deepEqual([...keys].reverse().sort(), keys)
  assert.equal(vpnIpSortKey({ v6full: 'fd00:0:0:0:0:0:0:2' }), keys[4])
})
