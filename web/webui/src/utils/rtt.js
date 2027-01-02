// Values are milliseconds. Preserve all three fractional digits from Core.
export function formatRtt(value) {
  if (value == null || value === '' || !Number.isFinite(Number(value))) return '-'
  return Number(value).toFixed(3) + ' ms'
}
