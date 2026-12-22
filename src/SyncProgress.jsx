// SPDX-License-Identifier: GPL-3.0-or-later

export function syncProgressMessage(progress) {
  if (!progress) return '';
  if (progress.phase === 'connecting') return 'Connecting to GaggiMate…';
  if (progress.phase === 'waiting_for_brew') return 'Waiting for the brew to finish…';
  if (progress.phase === 'reading_profiles') return 'Reading profiles…';
  if (progress.phase === 'reading_history') {
    return `Reading history: ${progress.scannedShots} of ${progress.totalShots} brews`;
  }
  if (progress.phase === 'uploading') {
    return `Uploading: ${progress.uploadedItems || 0} of ${progress.totalItems || 0} items`;
  }
  return 'Finishing your first sync…';
}

export function SyncMeter({ progress }) {
  if (!progress) return null;
  const [value, max] = progress.phase === 'reading_history'
    ? [progress.scannedShots, progress.totalShots]
    : [progress.uploadedItems, progress.totalItems];
  return max > 0 ? <progress aria-label={syncProgressMessage(progress)} value={value} max={max} /> : null;
}
