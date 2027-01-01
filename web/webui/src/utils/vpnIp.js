// Fixed-width components keep lexical ordering numeric, including compressed IPv6.
export function vpnIpSortKey({ v4, v6full }) {
  if (v4) return '4:' + v4.split('/')[0].split('.').map(n => n.padStart(3, '0')).join('.')
  if (!v6full) return ''
  const [left, right] = v6full.split('/')[0].toLowerCase().split('::')
  const head = left ? left.split(':') : []
  const tail = right ? right.split(':') : []
  const zeros = Array(Math.max(0, 8 - head.length - tail.length)).fill('0')
  return '6:' + [...head, ...zeros, ...tail].map(n => n.padStart(4, '0')).join(':')
}
