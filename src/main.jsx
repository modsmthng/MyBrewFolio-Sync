// SPDX-License-Identifier: GPL-3.0-or-later

import { render } from 'preact';
import { useEffect, useState } from 'preact/hooks';
import { invoke } from '@tauri-apps/api/core';
import { getVersion } from '@tauri-apps/api/app';
import { listen } from '@tauri-apps/api/event';
import { getCurrent, onOpenUrl } from '@tauri-apps/plugin-deep-link';
import './style.css';
import syncLogo from '../assets/textlogosync.svg';

function SyncLogo({ compact = false }) {
  return (
    <span className={`mark${compact ? ' compact' : ''}`} style={{ maskImage: `url(${syncLogo})`, WebkitMaskImage: `url(${syncLogo})` }}>
      <img className="visually-hidden" src={syncLogo} alt="MyBrewFolio Sync" />
    </span>
  );
}

function removeListener(unlisten, description) {
  // Tauri's unlisten callback can return a promise despite its void type.
  Promise.resolve().then(unlisten).catch(error => {
    console.error(`Unable to remove ${description}:`, error);
  });
}

function registerListener(registration, description) {
  let active = true;
  let unlisten;
  registration.then(stop => {
    if (active) unlisten = stop;
    else removeListener(stop, description);
  }).catch(error => {
    console.error(`Unable to register ${description}:`, error);
  });
  return () => {
    active = false;
    if (unlisten) removeListener(unlisten, description);
  };
}

export const FIRST_SYNCHRONIZATION_MESSAGE =
  'Your first sync may take a while, depending on your history. You can leave this page and come back later. Keep the Sync app or Docker container running.';

export function firstSynchronizationInProgress(status) {
  return Boolean(status?.connected && status?.syncing && !status?.lastSyncAt && !status?.lastError);
}

export function syncProgressMessage(progress) {
  if (!progress) return '';
  if (progress.phase === 'reading_history') {
    return `Reading history: ${progress.scannedShots} of ${progress.totalShots} brews`;
  }
  if (progress.phase === 'uploading') {
    return `Uploading: ${progress.uploadedItems || 0} of ${progress.totalItems || 0} items`;
  }
  return 'Finishing your first sync…';
}

const initialStatus = {
  connected: false,
  machineHost: 'gaggimate.local',
  machineReachable: false,
  syncing: false,
  lastSyncAt: null,
  lastError: null,
  lastErrorCode: null,
  syncProgress: null,
  profiles: 0,
  shots: 0,
  notes: 0,
  conflicts: 0,
  suppressed: 0,
  initialSyncConfigured: false,
  duplicatePolicy: 'reuse_matching',
  notesSyncStatus: 'one_way',
  notesSyncTargetDeviceId: null,
  notesSyncWriterDeviceId: null,
  thisDeviceId: null,
  notesSyncIntroSeen: false,
  noteBackups: [],
  issues: [],
};

export function formatDate(value) {
  if (!value) return 'Not synced yet';
  const date = new Date(value);
  return Number.isFinite(date.getTime()) ? date.toLocaleString() : 'Not synced yet';
}

export function statusTone(activeSyncActivity, message, messageTone, engineError) {
  if (engineError) return 'error';
  if (activeSyncActivity) return 'working';
  if (message) return messageTone;
  return 'info';
}

export function dashboardEngineError(status, acknowledgedLastError = '') {
  if (!status?.lastError || status.lastError === acknowledgedLastError) return '';
  if (['GAGGIMATE_UNREACHABLE', 'GAGGIMATE_UNREACHABLE_RETRYING'].includes(status.lastErrorCode)) {
    if (status.machineReachable) return '';
    const machine = status.name?.trim() || status.machineHost?.trim() || 'GaggiMate';
    if (status.lastErrorCode === 'GAGGIMATE_UNREACHABLE_RETRYING') {
      return `The ${machine} could not be reached. Trying again, this may take a few minutes. Please wait.`;
    }
    const address = status.machineHost?.trim() || 'its configured address';
    return `The ${machine} could not be reached. Make sure MyBrewFolio Sync can access your local network, then restart the app. Also check that the machine is reachable at ${address}.`;
  }
  return status.lastError;
}

function SyncSpinner() {
  return <span className="sync-spinner" aria-hidden="true" />;
}

function ActionLabel({ active, activeText, children }) {
  return (
    <span className="action-label">
      {active ? <SyncSpinner /> : null}
      {active ? activeText : children}
    </span>
  );
}

function ExternalLink({ page, machineId, children, className = '', ...buttonProps }) {
  return (
    <button
      type="button"
      className={`text-link ${className}`.trim()}
      onClick={() => invoke('open_mybrewfolio_page', machineId ? { page, machineId } : { page }).catch(() => {})}
      {...buttonProps}
    >
      {children}
    </button>
  );
}

function AppFooter() {
  return (
    <footer className="app-footer" aria-label="MyBrewFolio links">
      <ExternalLink page="syncHelp">Support</ExternalLink>
      <span aria-hidden="true">·</span>
      <ExternalLink page="privacy">Privacy</ExternalLink>
    </footer>
  );
}

function StatusPill({ status }) {
  const kind = status.connected ? 'ok' : 'idle';
  return <span className={`status status-${kind}`}>{status.connected ? 'Connected' : 'Not connected'}</span>;
}

const syncActivityLabels = {
  sync: 'Synchronizing with GaggiMate…',
  'first-sync': 'Running the first synchronization…',
  retry: 'Retrying failed Sync items…',
  'resync-preview': 'Reading the complete GaggiMate library…',
  'resync-apply': 'Applying the complete resync…',
  'notes-activation': 'Backing up GaggiMate Notes…',
  'notes-backup': 'Backing up GaggiMate Notes…',
  'notes-write': 'Enabling two-way Notes Sync…',
  'notes-restore': 'Restoring GaggiMate Notes…',
};

function visibleDashboardStatus(activeSyncActivity, status, message, engineError) {
  if (engineError) return engineError;
  if (!activeSyncActivity) return message;
  if (status.syncProgress) return `First sync: ${syncProgressMessage(status.syncProgress)}`;
  if (firstSynchronizationInProgress(status)) return FIRST_SYNCHRONIZATION_MESSAGE;
  return syncActivityLabels[activeSyncActivity];
}

function UpdateSettings({ updateStatus, showUpdateDialog, busy, checkForUpdates, restartAfterUpdate, appVersion }) {
  let updateAction = <button type="button" className="secondary inline-action" disabled={busy} onClick={checkForUpdates}>Check for updates</button>;
  if (updateStatus.kind === 'installed') {
    updateAction = <>
      <p className="muted">Update {updateStatus.version} is installed.</p>
      {!showUpdateDialog ? (
        <button type="button" className="primary inline-action" onClick={restartAfterUpdate}>
          {updateStatus.restartRequested ? 'Restart scheduled' : 'Restart Sync'}
        </button>
      ) : null}
    </>;
  } else if (updateStatus.kind === 'storeManaged') {
    updateAction = <p className="muted">Updates are managed by Microsoft Store.</p>;
  }
  return (
    <section className="card settings">
      <h3>Updates</h3>
      {updateStatus.kind === 'available' ? <output className="update-available" aria-live="polite">Update {updateStatus.version} is available.</output> : null}
      {updateAction}
      <p className="muted app-version">Installed version {appVersion || '…'}</p>
    </section>
  );
}

export function Setup({ status, refresh, externalNotice }) {
  const [host, setHost] = useState(status.machineHost || 'gaggimate.local');
  const [machineName, setMachineName] = useState(status.machineName || 'GaggiMate');
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState('');
  let reconnectMessage = '';
  if (status.lastErrorCode === 'SYNC_REAUTH_REQUIRED') {
    reconnectMessage = 'Your MyBrewFolio connection needs to be renewed. Sign in again to resume syncing.';
  } else if (status.lastErrorCode === 'SYNC_DEVICE_REVOKED') {
    reconnectMessage = 'This Sync installation was disconnected in MyBrewFolio. Sign in again to reconnect it.';
  }
  let connectLabel = 'Connect MyBrewFolio';
  if (busy) connectLabel = 'Opening browser…';
  else if (reconnectMessage) connectLabel = 'Sign in again';

  const connect = async () => {
    const cleanName = machineName.trim();
    if (!reconnectMessage && (Array.from(cleanName).length < 1 || Array.from(cleanName).length > 24)) {
      setMessage('Enter a machine name with 1–24 characters.');
      return;
    }
    setBusy(true);
    setMessage('');
    try {
      if (!reconnectMessage) await invoke('set_machine_host', { host });
      if (reconnectMessage) await invoke('begin_oauth');
      else await invoke('begin_oauth', { machineName: cleanName });
      setMessage('Confirm the connection in your browser. This window will continue automatically.');
    } catch (error) {
      setMessage(String(error));
    } finally {
      setBusy(false);
      refresh();
    }
  };

  return (
    <main className="shell setup">
      <header className="brand-row">
        <SyncLogo />
        <span className="alpha-label">ALPHA</span>
      </header>
      {reconnectMessage ? <section className="card reconnect-notice" role="alert"><h2>Sign in again</h2><p>{reconnectMessage}</p></section> : null}
      <section className="hero">
        <p className="eyebrow">MYBREWFOLIO SYNC</p>
        <h1>Your smart coffee machine library, available everywhere.</h1>
        <p>Shots, profiles, and Notes are copied to your private MyBrewFolio library. If you enable Two-way Notes Sync, only Notes can also be updated on your machine.</p>
        <ExternalLink page="syncHelp" className="setup-help">Sync help</ExternalLink>
      </section>
      <ol className="steps">
        <li className="done"><span>1</span><div><strong>Install Sync</strong><small>Done on this computer</small></div></li>
        <li><span>2</span><div><strong>Connect MyBrewFolio</strong><small>Confirm sign-in in your browser</small></div></li>
        {!reconnectMessage ? <li><span>3</span><div><strong>Choose GaggiMate</strong><small>Add or select a machine after sign-in</small></div></li> : null}
      </ol>
      {!reconnectMessage ? <label className="field">
        <span>GaggiMate hostname or local IP</span>
        <input value={host} onInput={event => setHost(event.currentTarget.value)} placeholder="gaggimate.local" />
      </label> : null}
      {!reconnectMessage ? <label className="field setup-machine-name"><span>Machine name in MyBrewFolio</span><input value={machineName} onInput={event => setMachineName(event.currentTarget.value)} aria-label="Machine name in MyBrewFolio" /></label> : null}
      <button type="button" className="primary" disabled={busy} onClick={connect}>{connectLabel}</button>
      {message ? <p className="message" aria-live="polite">{message}</p> : null}
      {!message && externalNotice ? (
        <div className="message disconnect-notice" aria-live="polite">
          <span>{externalNotice.message}</span>
          {externalNotice.page ? <ExternalLink page={externalNotice.page}>{externalNotice.action}</ExternalLink> : null}
        </div>
      ) : null}
      <p className="privacy">The local address stays on this computer. Only the library content you synchronize is sent to MyBrewFolio.</p>
      <AppFooter />
    </main>
  );
}

function machineIdOf(machine) {
  return machine?.machineId || machine?.id || '';
}

export function MachineManager({ machines, selectedMachineId, onSelectMachine, refresh, disabled }) {
  const [adding, setAdding] = useState(false);
  const [mode, setMode] = useState('new');
  const [availableMachines, setAvailableMachines] = useState([]);
  const [name, setName] = useState('');
  const [existingId, setExistingId] = useState('');
  const [host, setHost] = useState('gaggimate.local');
  const [rename, setRename] = useState('');
  const [confirmRemove, setConfirmRemove] = useState(false);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState('');
  const selectedMachine = machines.find(machine => machineIdOf(machine) === selectedMachineId) || machines[0];
  const selectedId = machineIdOf(selectedMachine);
  const available = availableMachines.filter(machine => !machines.some(connected => machineIdOf(connected) === machineIdOf(machine)));

  useEffect(() => {
    setRename(selectedMachine?.name || '');
    setConfirmRemove(false);
  }, [selectedId, selectedMachine?.name]);

  const openAdd = async () => {
    setAdding(true);
    setNotice('');
    setBusy(true);
    try {
      const result = await invoke('list_account_machines');
      setAvailableMachines(Array.isArray(result) ? result : result?.machines || []);
    } catch (error) {
      setNotice(`Could not load account machines: ${String(error)}`);
    } finally {
      setBusy(false);
    }
  };

  const addMachine = async () => {
    const cleanName = name.trim();
    if (mode === 'new' && (Array.from(cleanName).length < 1 || Array.from(cleanName).length > 24)) {
      setNotice('Enter a machine name with 1–24 characters.');
      return;
    }
    if (mode === 'existing' && !existingId) {
      setNotice('Choose a machine from your account.');
      return;
    }
    setBusy(true);
    setNotice('');
    try {
      const result = mode === 'new'
        ? await invoke('add_machine', { name: cleanName, host: host.trim() })
        : await invoke('connect_machine', { machineId: existingId, host: host.trim() });
      setAdding(false);
      setName('');
      await refresh();
      const createdId = typeof result === 'string' ? result : machineIdOf(result);
      const nextId = createdId || (mode === 'existing' ? existingId : '');
      if (nextId) onSelectMachine(nextId);
      setNotice(mode === 'new' ? 'Machine added.' : 'Machine connected.');
    } catch (error) {
      setNotice(String(error));
    } finally {
      setBusy(false);
    }
  };

  const renameMachine = async () => {
    const cleanName = rename.trim();
    if (Array.from(cleanName).length < 1 || Array.from(cleanName).length > 24) {
      setNotice('Enter a machine name with 1–24 characters.');
      return;
    }
    setBusy(true);
    try {
      await invoke('rename_machine', { machineId: selectedId, name: cleanName });
      await refresh();
      setNotice('Machine renamed.');
    } catch (error) {
      setNotice(String(error));
    } finally {
      setBusy(false);
    }
  };

  const removeMachine = async () => {
    setBusy(true);
    try {
      await invoke('remove_machine', { machineId: selectedId });
      setConfirmRemove(false);
      onSelectMachine(machineIdOf(machines.find(machine => machineIdOf(machine) !== selectedId)));
      await refresh();
      setNotice('Machine removed from this installation. Its library remains in MyBrewFolio.');
    } catch (error) {
      setNotice(String(error));
    } finally {
      setBusy(false);
    }
  };

  let addButtonLabel = mode === 'new' ? 'Create machine' : 'Connect machine';
  if (busy) addButtonLabel = 'Connecting…';

  return (
    <section className="card settings machine-manager" aria-label="Machines">
      <div className="machine-manager-title">
        <div><h2>Machines</h2><p className="muted">Choose a GaggiMate to view its Sync status and settings.</p></div>
        <button type="button" className="secondary compact-button" disabled={disabled || busy} onClick={openAdd}>Add machine</button>
      </div>
      {machines.length ? (
        <fieldset className="machine-list">
          <legend className="visually-hidden">Connected machines</legend>
          {machines.map(machine => {
            const id = machineIdOf(machine);
            const machineHasError = Boolean(dashboardEngineError(machine));
            let machineState = 'Connected';
            let machineStateClass = 'ok';
            if (machine.syncing) {
              machineState = 'Syncing';
              machineStateClass = 'working';
            } else if (machineHasError || machine.machineReachable === false) {
              machineState = machineHasError ? 'Needs attention' : 'Offline';
              machineStateClass = 'error';
            }
            return (
              <button type="button" key={id} className={`machine-choice ${selectedId === id ? 'selected' : ''}`} aria-pressed={selectedId === id} onClick={() => onSelectMachine(id)}>
                <span><strong>{machine.name || 'GaggiMate'}</strong><small>{machine.machineHost || 'Address not set'}</small></span>
                <span className={`machine-state ${machineStateClass}`}>{machineState}</span>
              </button>
            );
          })}
        </fieldset>
      ) : <p className="muted">No machine is connected to this installation yet.</p>}
      {selectedMachine ? (
        <div className="machine-edit">
          <label className="field"><span>Machine name</span><input aria-label="Machine name" value={rename} onInput={event => setRename(event.currentTarget.value)} /></label>
          <button type="button" className="secondary compact-button" disabled={disabled || busy || rename.trim() === selectedMachine.name} onClick={renameMachine}>Save name</button>
          {confirmRemove ? (
            <div className="remove-machine-confirm" role="alertdialog" aria-label="Remove machine">
              <p>Remove {selectedMachine.name} from this installation? Its data stays in MyBrewFolio.</p>
              <div className="button-row"><button type="button" className="secondary compact-button" disabled={busy} onClick={() => setConfirmRemove(false)}>Cancel</button><button type="button" className="secondary compact-button danger-action" disabled={busy} onClick={removeMachine}>Remove machine</button></div>
            </div>
          ) : <button type="button" className="text-link danger-action" disabled={disabled || busy} onClick={() => setConfirmRemove(true)}>Remove machine</button>}
        </div>
      ) : null}
      {adding ? (
        <div className="machine-add-form">
          <h3>Add a machine</h3>
          <fieldset className="machine-add-modes">
            <legend className="visually-hidden">Machine type</legend>
            <label><input type="radio" name="machine-mode" checked={mode === 'new'} onChange={() => setMode('new')} /> New machine</label>
            <label><input type="radio" name="machine-mode" checked={mode === 'existing'} onChange={() => setMode('existing')} /> Existing machine</label>
          </fieldset>
          {mode === 'new' ? <label className="field"><span>Name in MyBrewFolio</span><input aria-label="New machine name" value={name} onInput={event => setName(event.currentTarget.value)} placeholder="Kitchen GaggiMate" /></label> : (
            <label className="field"><span>Machine in your account</span><select aria-label="Existing machine" value={existingId} onChange={event => setExistingId(event.currentTarget.value)}><option value="">Choose a machine</option>{available.map(machine => <option key={machineIdOf(machine)} value={machineIdOf(machine)}>{machine.name}</option>)}</select>{!available.length ? <small>No other machines are available in this account.</small> : null}</label>
          )}
          <label className="field"><span>GaggiMate hostname or local IP</span><input aria-label="New machine address" value={host} onInput={event => setHost(event.currentTarget.value)} placeholder="gaggimate.local" /></label>
          <div className="button-row"><button type="button" className="secondary compact-button" disabled={busy} onClick={() => setAdding(false)}>Cancel</button><button type="button" className="primary compact-button" disabled={busy} onClick={addMachine}>{addButtonLabel}</button></div>
          <p className="muted">The local address stays on this computer.</p>
        </div>
      ) : null}
      {notice ? <output className="message">{notice}</output> : null}
    </section>
  );
}

export function Dashboard({ status, refresh, onDisconnected, disconnectRequestToken }) {
  const machines = Array.isArray(status.machines) ? status.machines : null;
  const [selectedMachineId, setSelectedMachineId] = useState(machineIdOf(machines?.[0]));
  const selectedMachine = machines?.find(machine => machineIdOf(machine) === selectedMachineId) || machines?.[0];
  const machineId = machineIdOf(selectedMachine);
  let machineStatus = status;
  if (machines) {
    machineStatus = selectedMachine ? { ...status, ...selectedMachine, connected: true } : null;
  }
  const hasMachine = Boolean(machineStatus);
  const [autostart, setAutostart] = useState(true);
  const [autostartStatus, setAutostartStatus] = useState({
    enabled: true,
    requiresWindowsSettings: false,
    blockedByPolicy: false,
    migrationAvailable: false,
  });
  const [hideAppIcon, setHideAppIconState] = useState(false);
  const [host, setHost] = useState(machineStatus?.machineHost || 'gaggimate.local');
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState('');
  const [messageTone, setMessageTone] = useState('success');
  const [acknowledgedLastError, setAcknowledgedLastError] = useState('');
  const [appVersion, setAppVersion] = useState('');
  const [syncActivity, setSyncActivity] = useState('');
  const [updateStatus, setUpdateStatus] = useState({ kind: 'unknown' });
  const [showUpdateDialog, setShowUpdateDialog] = useState(false);
  const [confirmDisconnect, setConfirmDisconnect] = useState(false);

  useEffect(() => {
    if (machines && !machines.some(machine => machineIdOf(machine) === selectedMachineId)) {
      setSelectedMachineId(machineIdOf(machines[0]));
    }
  }, [machines, selectedMachineId]);

  useEffect(() => {
    setHost(machineStatus?.machineHost || 'gaggimate.local');
  }, [machineId, machineStatus?.machineHost]);

  const showStatusMessage = (text, tone = 'success') => {
    if (tone === 'success' && machineStatus?.lastError) setAcknowledgedLastError(machineStatus.lastError);
    setMessageTone(tone);
    setMessage(text);
  };

  useEffect(() => {
    if (!message || messageTone !== 'success') return undefined;
    const timer = globalThis.setTimeout(() => setMessage(''), 4_000);
    return () => globalThis.clearTimeout(timer);
  }, [message, messageTone]);

  useEffect(() => {
    if (!machineStatus?.lastError) setAcknowledgedLastError('');
  }, [machineStatus?.lastError, machineId]);

  useEffect(() => {
    invoke('get_autostart_status')
      .then(result => {
        setAutostartStatus(result);
        setAutostart(result.enabled);
      })
      .catch(() => {
        setAutostart(false);
        setAutostartStatus(current => ({ ...current, enabled: false }));
      });
    invoke('get_hide_app_icon').then(setHideAppIconState).catch(() => setHideAppIconState(false));
    getVersion().then(setAppVersion).catch(() => setAppVersion('Unknown'));
    invoke('get_update_status')
      .then(result => {
        const next = result || { kind: 'unknown' };
        setUpdateStatus(next);
        setShowUpdateDialog(next.kind === 'available' && next.promptPending);
      })
      .catch(() => {
        // A background update check must never interrupt synchronization.
      });
  }, []);
  useEffect(() => {
    if (disconnectRequestToken > 0) setConfirmDisconnect(true);
  }, [disconnectRequestToken]);
  const syncNow = async () => {
    setBusy(true);
    setSyncActivity('sync');
    setMessage('');
    try {
      if (machineId) await invoke('sync_now', { machineId });
      else await invoke('sync_now');
      showStatusMessage('Synchronization completed.');
    } catch (error) {
      showStatusMessage(String(error), 'error');
    } finally {
      setBusy(false);
      setSyncActivity('');
      refresh();
    }
  };

  const saveHost = async () => {
    setBusy(true);
    try {
      await invoke('set_machine_host', machineId ? { machineId, host } : { host });
      showStatusMessage('Machine address saved.');
      refresh();
    } catch (error) {
      showStatusMessage(String(error), 'error');
    } finally {
      setBusy(false);
    }
  };

  const toggleAutostart = async event => {
    const checked = event.currentTarget.checked;
    setAutostart(checked);
    setBusy(true);
    try {
      const result = await invoke('set_autostart_enabled', { enabled: checked });
      setAutostartStatus(result);
      setAutostart(result.enabled);
      if (result.enabled !== checked) {
        if (checked && result.requiresWindowsSettings) {
          showStatusMessage('Windows has disabled startup for Sync. Re-enable it in Settings > Apps > Startup.');
        } else if (checked && result.blockedByPolicy) {
          showStatusMessage('Windows or your organization has blocked startup for Sync.', 'error');
        } else {
          showStatusMessage(checked
            ? 'Could not enable startup for Sync.'
            : 'Could not disable startup for Sync.', 'error');
        }
      }
    } catch (error) {
      setAutostart(!checked);
      showStatusMessage(String(error), 'error');
    } finally {
      setBusy(false);
    }
  };

  const toggleAppIcon = async event => {
    const hidden = event.currentTarget.checked;
    setHideAppIconState(hidden);
    setBusy(true);
    try {
      await invoke('set_hide_app_icon', { hidden });
      showStatusMessage(hidden
        ? 'App icon hidden. Use the menu bar or tray icon to open Sync.'
        : 'App icon is visible again.');
    } catch (error) {
      setHideAppIconState(!hidden);
      showStatusMessage(String(error), 'error');
    } finally {
      setBusy(false);
    }
  };

  const disconnect = async () => {
    setBusy(true);
    try {
      const result = await invoke('disconnect_account');
      setConfirmDisconnect(false);
      await onDisconnected(result);
    } catch (error) {
      showStatusMessage(String(error), 'error');
    } finally {
      setBusy(false);
    }
  };

  useEffect(() => {
    return registerListener(listen('update-status-changed', event => {
      const next = event.payload || { kind: 'unknown' };
      if (next.kind === 'error') {
        showStatusMessage(next.message, 'error');
        return;
      }
      setUpdateStatus(next);
      if (next.kind === 'available' && next.promptPending) setShowUpdateDialog(true);
    }), 'update status listener');
  }, []);

  const checkForUpdates = async () => {
    setBusy(true);
    showStatusMessage('Checking for updates…', 'info');
    try {
      const next = await invoke('check_update');
      if (next.kind === 'error') {
        showStatusMessage(next.message, 'error');
        return;
      }
      setUpdateStatus(next);
      setShowUpdateDialog(next.kind === 'available' && next.promptPending);
      if (next.kind === 'upToDate') showStatusMessage('MyBrewFolio Sync is up to date.');
      else if (next.kind === 'storeManaged') showStatusMessage('Updates are managed by Microsoft Store.');
      else if (next.kind === 'notConfigured') showStatusMessage('Automatic updates are not available in this development build.');
    } catch {
      showStatusMessage('Unable to check for updates. Sync will try again later.', 'error');
    } finally {
      setBusy(false);
    }
  };

  const installUpdate = async () => {
    setBusy(true);
    try {
      const next = await invoke('install_update');
      if (next.kind === 'error') {
        showStatusMessage(next.message, 'error');
        return;
      }
      setUpdateStatus(next);
      if (next.kind === 'installed') setShowUpdateDialog(true);
      else if (next.kind === 'upToDate') {
        setShowUpdateDialog(false);
        showStatusMessage('MyBrewFolio Sync is up to date.');
      }
    } catch {
      showStatusMessage('Unable to install the update. Please try again later.', 'error');
    } finally {
      setBusy(false);
    }
  };

  const laterUpdate = async () => {
    try {
      const next = await invoke('dismiss_update');
      setUpdateStatus(next);
      setShowUpdateDialog(false);
    } catch {
      showStatusMessage('Unable to postpone the update reminder. Please try again.', 'error');
    }
  };

  const restartAfterUpdate = async () => {
    try {
      const next = await invoke('restart_after_update');
      setUpdateStatus(next);
      if (next.restartRequested) {
        if (next.restartWaitingForSync) {
          showStatusMessage('Restarting after the current synchronization finishes.', 'info');
        }
      }
    } catch {
      showStatusMessage('Unable to restart Sync. Please restart it manually.', 'error');
    }
  };

  const activeSyncActivity = syncActivity || (machineStatus?.syncing ? 'sync' : '');
  const engineError = dashboardEngineError(machineStatus, acknowledgedLastError);
  const visibleStatusMessage = visibleDashboardStatus(activeSyncActivity, machineStatus, message, engineError);
  const visibleStatusTone = statusTone(activeSyncActivity, message, messageTone, engineError);
  return (
    <DashboardContent
      status={machineStatus || status}
      hasMachine={hasMachine}
      machines={machines}
      selectedMachineId={machineId}
      onSelectMachine={setSelectedMachineId}
      refresh={refresh}
      visibleStatusMessage={visibleStatusMessage}
      visibleStatusTone={visibleStatusTone}
      busy={busy}
      activeSyncActivity={activeSyncActivity}
      syncNow={syncNow}
      host={host}
      setHost={setHost}
      saveHost={saveHost}
      updateStatus={updateStatus}
      showUpdateDialog={showUpdateDialog}
      checkForUpdates={checkForUpdates}
      restartAfterUpdate={restartAfterUpdate}
      appVersion={appVersion}
      autostart={autostart}
      autostartStatus={autostartStatus}
      hideAppIcon={hideAppIcon}
      toggleAutostart={toggleAutostart}
      toggleAppIcon={toggleAppIcon}
      confirmDisconnect={confirmDisconnect}
      setConfirmDisconnect={setConfirmDisconnect}
      disconnect={disconnect}
      laterUpdate={laterUpdate}
      installUpdate={installUpdate}
    />
  );
}

function LocalConnectionCard({ status, host, setHost, saveHost, busy }) {
  return (
    <section className="card settings">
      <h3>Local connection</h3>
      <div className="inline-field"><input aria-label="GaggiMate hostname or local IP" value={host} onInput={event => setHost(event.currentTarget.value)} /><button type="button" onClick={saveHost} disabled={busy}>Save</button></div>
      <p className="muted">The machine address stays on this computer.</p>
      {status.issues?.length ? <p className="muted">{status.issues.length} local items need attention. Review and retry them in MyBrewFolio.</p> : null}
    </section>
  );
}

function MachineDashboardCards({ status, hasMachine, selectedMachineId, busy, activeSyncActivity, syncNow, host, setHost, saveHost }) {
  if (!hasMachine) return null;
  const hasSuccessfulSync = Boolean(status.lastSyncAt && Number.isFinite(new Date(status.lastSyncAt).getTime()));
  const awaitingFirstSyncSetup = !status.initialSyncConfigured && !hasSuccessfulSync;
  return (
    <>
      {awaitingFirstSyncSetup ? (
        <section className="card first-sync" aria-label="First sync setup">
          <h2>First Sync</h2>
          <p className="muted">Open Sync settings on MyBrewFolio for your first sync. Choose your Sync preferences and start importing your GaggiMate library.</p>
          <ExternalLink page="accountSync" machineId={selectedMachineId} className="primary" aria-label="Open Sync settings for first sync">Open Sync settings</ExternalLink>
        </section>
      ) : (
        <>
          <section className="overview card">
            <div><small>Last successful sync</small><strong>{formatDate(status.lastSyncAt)}</strong></div>
            <button type="button" className="primary compact-button" disabled={busy || status.syncing} onClick={syncNow}>
              <ActionLabel active={activeSyncActivity === 'sync'} activeText="Syncing…">Sync now</ActionLabel>
            </button>
          </section>
          <section className="counts">
            <article className="card"><strong>{status.shots}</strong><span>Shots</span></article>
            <article className="card"><strong>{status.profiles}</strong><span>Profiles</span></article>
            <article className="card"><strong>{status.notes}</strong><span>Notes</span></article>
          </section>
          <section className="card settings">
            <h3>Manage Sync in MyBrewFolio</h3>
            <p className="muted">Manage matching preferences, Notes, backups, conflicts and complete resync in your account.</p>
            <ExternalLink page="accountSync" machineId={selectedMachineId} className="primary">Open Sync settings</ExternalLink>
          </section>
        </>
      )}
      <LocalConnectionCard status={status} host={host} setHost={setHost} saveHost={saveHost} busy={busy} />
    </>
  );
}

function BackgroundAppSettings({ autostart, autostartStatus, hideAppIcon, toggleAutostart, toggleAppIcon, busy }) {
  return (
    <section className="card settings background-app-settings">
      <h3>Background app</h3>
      <label className="toggle"><input type="checkbox" checked={autostart} onChange={toggleAutostart} disabled={busy || autostartStatus.requiresWindowsSettings || autostartStatus.blockedByPolicy} /><span>Start Sync with this computer</span></label>
      {autostartStatus.migrationAvailable ? (
        <p className="muted app-visibility-help">Windows needs a one-time confirmation to keep your existing startup choice. Turn this on and accept the Windows prompt.</p>
      ) : null}
      {autostartStatus.requiresWindowsSettings ? (
        <p className="muted app-visibility-help">Windows has disabled startup for Sync. Re-enable it in Settings &gt; Apps &gt; Startup.</p>
      ) : null}
      {autostartStatus.blockedByPolicy ? (
        <p className="muted app-visibility-help">Startup for Sync is disabled by Windows or your organization.</p>
      ) : null}
      <label className="toggle"><input type="checkbox" checked={hideAppIcon} onChange={toggleAppIcon} disabled={busy} /><span>Hide app icon from Dock or taskbar</span></label>
      <p className="muted app-visibility-help">The menu bar or tray icon stays available so you can reopen Sync at any time.</p>
    </section>
  );
}

function AccountSettings({ confirmDisconnect, setConfirmDisconnect, disconnect, busy }) {
  return (
    <section className="card account-action">
      <h3>Account</h3>
      <p className="muted">This installation is connected to your private MyBrewFolio library.</p>
      {confirmDisconnect ? (
        <div className="disconnect-confirm" role="alertdialog" aria-labelledby="disconnect-title">
          <strong id="disconnect-title">Disconnect this computer?</strong>
          <div>
            <button type="button" className="secondary compact-button" disabled={busy} onClick={() => setConfirmDisconnect(false)}>Cancel</button>
            <button type="button" className="primary compact-button" disabled={busy} onClick={disconnect}>Disconnect</button>
          </div>
        </div>
      ) : (
        <button type="button" className="secondary" disabled={busy} onClick={() => setConfirmDisconnect(true)}>Disconnect account</button>
      )}
    </section>
  );
}

function UpdateDialogs({ showUpdateDialog, updateStatus, busy, laterUpdate, installUpdate, restartAfterUpdate }) {
  if (!showUpdateDialog) return null;
  if (updateStatus.kind === 'available') {
    return (
      <section className="card modal-card" role="alertdialog" aria-labelledby="update-available-title">
        <div className="modal-title-row"><h2 id="update-available-title">Update available</h2></div>
        <p>MyBrewFolio Sync {updateStatus.version} is ready to install.</p>
        <div className="dialog-actions">
          <button type="button" className="secondary compact-button" disabled={busy} onClick={laterUpdate}>Later</button>
          <button type="button" className="primary compact-button" disabled={busy} onClick={installUpdate}>Install update</button>
        </div>
      </section>
    );
  }
  if (updateStatus.kind === 'installed') {
    return (
      <section className="card modal-card" role="alertdialog" aria-labelledby="update-installed-title">
        <div className="modal-title-row"><h2 id="update-installed-title">Update installed</h2></div>
        <p>MyBrewFolio Sync {updateStatus.version} is installed. Restart Sync to use the new version.</p>
        {updateStatus.restartWaitingForSync ? <p className="muted">Restarting after the current synchronization finishes.</p> : null}
        <div className="dialog-actions">
          <button type="button" className="primary compact-button" onClick={restartAfterUpdate}>
            {updateStatus.restartRequested ? 'Restart scheduled' : 'Restart Sync'}
          </button>
        </div>
      </section>
    );
  }
  return null;
}

function DashboardContent({
  status, hasMachine, machines, selectedMachineId, onSelectMachine, refresh,
  visibleStatusMessage, visibleStatusTone, busy, activeSyncActivity, syncNow,
  host, setHost, saveHost, updateStatus, showUpdateDialog, checkForUpdates,
  restartAfterUpdate, appVersion, autostart, autostartStatus, hideAppIcon,
  toggleAutostart, toggleAppIcon, confirmDisconnect, setConfirmDisconnect,
  disconnect, laterUpdate, installUpdate,
}) {
  return (
    <main className="shell">
      <header className="brand-row dashboard-header">
        <div><SyncLogo compact /><h1 className="visually-hidden">MyBrewFolio Sync</h1></div>
        <StatusPill status={status} />
      </header>
      {visibleStatusMessage ? (
        <output className={`central-status central-status-${visibleStatusTone}`} aria-live="polite">
          <strong>{visibleStatusMessage}</strong>
        </output>
      ) : null}
      {machines ? <MachineManager machines={machines} selectedMachineId={selectedMachineId} onSelectMachine={onSelectMachine} refresh={refresh} disabled={busy} /> : null}
      <MachineDashboardCards status={status} hasMachine={hasMachine} selectedMachineId={selectedMachineId} busy={busy} activeSyncActivity={activeSyncActivity} syncNow={syncNow} host={host} setHost={setHost} saveHost={saveHost} />
      <h2 className="section-title">App settings</h2>
      <UpdateSettings updateStatus={updateStatus} showUpdateDialog={showUpdateDialog} busy={busy} checkForUpdates={checkForUpdates} restartAfterUpdate={restartAfterUpdate} appVersion={appVersion} />
      <BackgroundAppSettings autostart={autostart} autostartStatus={autostartStatus} hideAppIcon={hideAppIcon} toggleAutostart={toggleAutostart} toggleAppIcon={toggleAppIcon} busy={busy} />
      <AccountSettings confirmDisconnect={confirmDisconnect} setConfirmDisconnect={setConfirmDisconnect} disconnect={disconnect} busy={busy} />
      <UpdateDialogs showUpdateDialog={showUpdateDialog} updateStatus={updateStatus} busy={busy} laterUpdate={laterUpdate} installUpdate={installUpdate} restartAfterUpdate={restartAfterUpdate} />
      <AppFooter />
    </main>
  );
}

export function App() {
  const [status, setStatus] = useState(initialStatus);
  const [loading, setLoading] = useState(true);
  const [oauthError, setOauthError] = useState('');
  const [disconnectNotice, setDisconnectNotice] = useState(null);
  const [disconnectRequestToken, setDisconnectRequestToken] = useState(0);
  const refresh = async () => {
    try {
      setStatus(await invoke('get_status'));
    } catch (error) {
      // Keep the last known status; the next poll will retry automatically.
      console.error('Unable to refresh Sync status:', error);
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    invoke('frontend_ready').catch(() => {});
    const refreshInBackground = () => { void refresh(); };
    refreshInBackground();
    const poll = setInterval(refreshInBackground, 1000);
    const handleUrls = async urls => {
      // The desktop app's configured redirect URI is validated in Rust. Keep
      // this frontend check scheme agnostic so isolated development bundles
      // (for example mybrewfolio-sync-dev://) can complete the same flow.
      for (const callback of urls ?? []) {
        try {
          const url = new URL(callback);
          if (url.hostname !== 'oauth' || url.pathname !== '/callback') continue;
        } catch {
          continue;
        }
        try {
          if (await invoke('complete_oauth', { callbackUrl: callback })) {
            setOauthError('');
            setDisconnectNotice(null);
            await refresh();
            return;
          }
        } catch (error) {
          setOauthError(`MyBrewFolio could not finish connecting this installation: ${String(error)}`);
          return;
        }
      }
    };
    getCurrent().then(handleUrls).catch(() => {});
    const unlistenDeepLink = registerListener(onOpenUrl(handleUrls), 'OAuth deep link listener');
    const unlistenStatus = registerListener(listen('sync-status-changed', refreshInBackground), 'Sync status listener');
    const unlistenSync = registerListener(listen('sync-requested', () => {
      invoke('sync_now').finally(refresh).catch(error => {
        console.error('Unable to synchronize from the tray:', error);
      });
    }), 'tray sync listener');
    const unlistenDisconnect = registerListener(
      listen('disconnect-confirmation-requested', () => setDisconnectRequestToken(value => value + 1)),
      'disconnect confirmation listener',
    );
    return () => {
      clearInterval(poll);
      unlistenDeepLink();
      unlistenStatus();
      unlistenSync();
      unlistenDisconnect();
    };
  }, []);

  const handleDisconnected = async result => {
    if (!result?.credentialsRemoved) {
      setDisconnectNotice({
        message: 'Disconnected, but the stored sign-in could not be removed.',
        page: 'syncHelp',
        action: 'Get help',
      });
    } else if (!result?.serverRevoked) {
      setDisconnectNotice({
        message: 'Disconnected here. Revoke the installation at MyBrewFolio Account → Sync.',
        page: 'accountSync',
        action: 'Open Account → Sync',
      });
    } else {
      setDisconnectNotice({ message: 'This computer was disconnected.' });
    }
    await refresh();
  };

  if (loading) return <main className="shell loading">Loading MyBrewFolio Sync…</main>;
  return status.connected
    ? <Dashboard status={status} refresh={refresh} onDisconnected={handleDisconnected} disconnectRequestToken={disconnectRequestToken} />
    : <Setup status={status} refresh={refresh} externalNotice={oauthError ? { message: oauthError } : disconnectNotice} />;
}

const appRoot = document.getElementById('app');
if (appRoot) render(<App />, appRoot);
