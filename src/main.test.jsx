import { cleanup, fireEvent, render, screen } from '@testing-library/preact';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const { getCurrent, getVersion, handlers, invoke, listen, onOpenUrl } = vi.hoisted(() => ({
  getCurrent: vi.fn(),
  getVersion: vi.fn(),
  handlers: {},
  invoke: vi.fn(),
  listen: vi.fn(),
  onOpenUrl: vi.fn(),
}));

vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('@tauri-apps/api/app', () => ({ getVersion }));
vi.mock('@tauri-apps/api/event', () => ({ listen }));
vi.mock('@tauri-apps/plugin-deep-link', () => ({ getCurrent, onOpenUrl }));

import {
  App,
  Dashboard,
  FIRST_SYNCHRONIZATION_MESSAGE,
  Setup,
  dashboardEngineError,
  firstSynchronizationInProgress,
  formatDate,
  statusTone,
  syncProgressMessage,
} from './main.jsx';

const status = {
  connected: true, machineHost: 'gaggimate.local', machineReachable: true, syncing: false,
  lastSyncAt: null, lastError: null, profiles: 2, shots: 10, notes: 3, conflicts: 1,
  suppressed: 2, initialSyncConfigured: true, duplicatePolicy: 'reuse_matching',
  notesSyncStatus: 'one_way', notesSyncTargetDeviceId: null, notesSyncWriterDeviceId: null,
  thisDeviceId: 'this-device', notesSyncIntroSeen: true, noteBackups: [], issues: [],
};

const multiMachineStatus = {
  ...status,
  machines: [
    { machineId: 'kitchen-id', name: 'Kitchen', machineHost: 'kitchen.local', syncing: false, lastSyncAt: null, lastError: null, profiles: 2, shots: 10, notes: 3, issues: [], initialSyncConfigured: true },
    { machineId: 'office-id', name: 'Office', machineHost: 'office.local', syncing: false, lastSyncAt: null, lastError: null, profiles: 1, shots: 4, notes: 1, issues: [], initialSyncConfigured: true },
  ],
};

beforeEach(() => {
  Object.keys(handlers).forEach(key => delete handlers[key]);
  getCurrent.mockReset();
  getCurrent.mockResolvedValue([]);
  getVersion.mockReset();
  getVersion.mockResolvedValue('0.3.12');
  onOpenUrl.mockReset();
  onOpenUrl.mockImplementation(callback => {
    handlers.deepLink = callback;
    return Promise.resolve(() => {});
  });
  listen.mockReset();
  listen.mockImplementation((event, callback) => {
    handlers[event] = callback;
    return Promise.resolve(() => {});
  });
  invoke.mockReset();
  invoke.mockImplementation(command => {
    if (command === 'get_autostart_status') return Promise.resolve({ enabled: true, requiresWindowsSettings: false, blockedByPolicy: false, migrationAvailable: false });
    if (command === 'get_hide_app_icon') return Promise.resolve(false);
    if (command === 'get_update_status') return Promise.resolve({ kind: 'unknown' });
    return Promise.resolve(undefined);
  });
});

afterEach(cleanup);

describe('native events and logo accessibility', () => {
  let reportError;

  beforeEach(() => {
    reportError = vi.spyOn(console, 'error').mockImplementation(() => {});
    const defaultInvoke = invoke.getMockImplementation();
    invoke.mockImplementation((command, ...args) => command === 'get_status'
      ? Promise.resolve(status)
      : defaultInvoke(command, ...args));
  });

  afterEach(() => vi.restoreAllMocks());

  it.each(['setup', 'dashboard'])('provides a native image with alt text in %s', mode => {
    if (mode === 'setup') render(<Setup status={status} refresh={vi.fn()} externalNotice={null} />);
    else render(<Dashboard status={status} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    const image = screen.getByRole('img', { name: 'MyBrewFolio Sync' });
    expect(image.tagName).toBe('IMG');
    expect(image.getAttribute('src')).toMatch(/textlogosync\.svg$/);
  });

  it.each([
    ['deepLink', 'OAuth deep link listener'],
    ['sync-status-changed', 'Sync status listener'],
    ['sync-requested', 'tray sync listener'],
    ['disconnect-confirmation-requested', 'disconnect confirmation listener'],
    ['update-status-changed', 'update status listener'],
  ])('handles a rejected %s registration', async (event, description) => {
    const error = new Error('Native event registration failed');
    if (event === 'deepLink') onOpenUrl.mockRejectedValue(error);
    else {
      const defaultListen = listen.getMockImplementation();
      listen.mockImplementation((name, callback) => name === event
        ? Promise.reject(error)
        : defaultListen(name, callback));
    }
    render(<App />);
    await vi.waitFor(() => expect(reportError).toHaveBeenCalledWith(`Unable to register ${description}:`, error));
    expect(screen.getByRole('button', { name: 'Sync now' })).toBeTruthy();
  });

  it.each([
    'deepLink', 'sync-status-changed', 'sync-requested',
    'disconnect-confirmation-requested', 'update-status-changed',
  ])('removes %s when registration resolves after unmount', async event => {
    let finishRegistration;
    const registration = new Promise(resolve => { finishRegistration = resolve; });
    const stop = vi.fn().mockResolvedValue(undefined);
    if (event === 'deepLink') onOpenUrl.mockReturnValue(registration);
    else {
      const defaultListen = listen.getMockImplementation();
      listen.mockImplementation((name, callback) => name === event
        ? registration
        : defaultListen(name, callback));
    }
    const view = render(<App />);
    await vi.waitFor(() => expect(screen.getByRole('button', { name: 'Sync now' })).toBeTruthy());
    view.unmount();
    finishRegistration(stop);
    await vi.waitFor(() => expect(stop).toHaveBeenCalledTimes(1));
  });

  it('handles asynchronous listener cleanup failures', async () => {
    const error = new Error('Native event removal failed');
    const stop = vi.fn().mockRejectedValue(error);
    onOpenUrl.mockResolvedValue(stop);
    const view = render(<App />);
    await vi.waitFor(() => expect(screen.getByRole('button', { name: 'Sync now' })).toBeTruthy());
    view.unmount();
    await vi.waitFor(() => expect(reportError).toHaveBeenCalledWith('Unable to remove OAuth deep link listener:', error));
  });

  it('keeps the last status after a failed poll and recovers on the next poll', async () => {
    const timers = vi.spyOn(globalThis, 'setInterval');
    render(<App />);
    await vi.waitFor(() => expect(screen.getByRole('button', { name: 'Sync now' })).toBeTruthy());
    const poll = timers.mock.calls.find(([, delay]) => delay === 1000)[0];
    const error = new Error('Status is temporarily unavailable');
    const defaultInvoke = invoke.getMockImplementation();
    let failed = true;
    invoke.mockImplementation((command, ...args) => {
      if (command !== 'get_status') return defaultInvoke(command, ...args);
      return failed ? Promise.reject(error) : Promise.resolve({ ...status, connected: false });
    });
    poll();
    await vi.waitFor(() => expect(reportError).toHaveBeenCalledWith('Unable to refresh Sync status:', error));
    expect(screen.getByRole('button', { name: 'Sync now' })).toBeTruthy();
    failed = false;
    poll();
    await vi.waitFor(() => expect(screen.getByRole('button', { name: 'Connect MyBrewFolio' })).toBeTruthy());
  });

  it('handles a failed tray sync and refreshes status afterward', async () => {
    const error = new Error('Machine is offline');
    const defaultInvoke = invoke.getMockImplementation();
    invoke.mockImplementation((command, ...args) => command === 'sync_now'
      ? Promise.reject(error)
      : defaultInvoke(command, ...args));
    render(<App />);
    await vi.waitFor(() => expect(screen.getByRole('button', { name: 'Sync now' })).toBeTruthy());
    invoke.mockClear();
    handlers['sync-requested']();
    await vi.waitFor(() => expect(reportError).toHaveBeenCalledWith('Unable to synchronize from the tray:', error));
    expect(invoke).toHaveBeenCalledWith('get_status');
  });
});

describe('dashboard decisions', () => {
  it('explains a first synchronization while it is running', () => {
    expect(FIRST_SYNCHRONIZATION_MESSAGE).toBe(
      'Your first sync may take a while, depending on your history. You can leave this page and come back later. Keep the Sync app or Docker container running.',
    );
    expect(firstSynchronizationInProgress({ ...status, syncing: true })).toBe(true);
    expect(firstSynchronizationInProgress({ ...status, syncing: true, lastSyncAt: '2026-09-16T00:00:00Z' })).toBe(false);
    expect(firstSynchronizationInProgress({ ...status, syncing: true, lastError: 'The GaggiMate could not be reached' })).toBe(false);

    const view = render(<Dashboard status={{ ...status, syncing: true }} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    expect(screen.getByText(FIRST_SYNCHRONIZATION_MESSAGE)).toBeTruthy();

    view.rerender(<Dashboard status={{ ...status, syncing: true, lastSyncAt: '2026-09-16T00:00:00Z' }} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    expect(screen.queryByText(FIRST_SYNCHRONIZATION_MESSAGE)).toBeNull();
  });

  it('uses deterministic status priority', () => {
    expect(statusTone('sync', 'Saved', 'success', 'Error')).toBe('error');
    expect(statusTone('', 'Saved', 'success', 'Error')).toBe('error');
    expect(statusTone('', '', 'success', 'Error')).toBe('error');
    expect(statusTone('', '', 'success', '')).toBe('info');
  });

  it('labels unreachable errors with the machine name or configured address', () => {
    const unreachable = {
      ...status,
      machineReachable: false,
      lastError: 'The GaggiMate could not be reached',
      lastErrorCode: 'GAGGIMATE_UNREACHABLE',
      name: 'Kitchen',
    };
    expect(dashboardEngineError(unreachable)).toBe(
      'The Kitchen could not be reached. Make sure MyBrewFolio Sync can access your local network, then restart the app. Also check that the machine is reachable at gaggimate.local.',
    );
    expect(dashboardEngineError({ ...unreachable, name: '', machineHost: '192.168.178.140' })).toBe(
      'The 192.168.178.140 could not be reached. Make sure MyBrewFolio Sync can access your local network, then restart the app. Also check that the machine is reachable at 192.168.178.140.',
    );
    expect(dashboardEngineError({ ...unreachable, lastErrorCode: 'GAGGIMATE_UNREACHABLE_RETRYING' })).toBe(
      'The Kitchen could not be reached. Trying again, this may take a few minutes. Please wait.',
    );
    expect(dashboardEngineError({ ...unreachable, machineReachable: true })).toBe('');
    expect(dashboardEngineError(unreachable, unreachable.lastError)).toBe('');
    expect(dashboardEngineError({ ...unreachable, lastErrorCode: 'MYBREWFOLIO_UNREACHABLE' }))
      .toBe('The GaggiMate could not be reached');
  });

  it('shows the selected machine in the unreachable alert and clears it when status recovers', () => {
    const kitchen = {
      ...multiMachineStatus.machines[0],
      lastError: 'The GaggiMate could not be reached',
      lastErrorCode: 'GAGGIMATE_UNREACHABLE',
      machineReachable: false,
    };
    const view = render(
      <Dashboard
        status={{ ...multiMachineStatus, machines: [kitchen, multiMachineStatus.machines[1]] }}
        refresh={vi.fn()}
        onDisconnected={vi.fn()}
        disconnectRequestToken={0}
      />,
    );
    expect(screen.getByText(/The Kitchen could not be reached\. Make sure MyBrewFolio Sync/)).toBeTruthy();

    view.rerender(
      <Dashboard
        status={{
          ...multiMachineStatus,
          machines: [{ ...kitchen, machineReachable: true }, multiMachineStatus.machines[1]],
        }}
        refresh={vi.fn()}
        onDisconnected={vi.fn()}
        disconnectRequestToken={0}
      />,
    );
    expect(screen.queryByText(/The Kitchen could not be reached/)).toBeNull();

    view.rerender(
      <Dashboard
        status={{
          ...multiMachineStatus,
          machines: [{ ...kitchen, lastError: null, lastErrorCode: null, machineReachable: true }, multiMachineStatus.machines[1]],
        }}
        refresh={vi.fn()}
        onDisconnected={vi.fn()}
        disconnectRequestToken={0}
      />,
    );
    expect(screen.queryByText(/The Kitchen could not be reached/)).toBeNull();
  });

  it('shows safe first-sync progress for every phase', () => {
    expect(
      syncProgressMessage({ phase: 'reading_history', scannedShots: 8, totalShots: 20 }),
    ).toBe('Reading history: 8 of 20 brews');
    expect(
      syncProgressMessage({
        phase: 'uploading',
        scannedShots: 20,
        totalShots: 20,
        uploadedItems: 25,
        totalItems: 40,
      }),
    ).toBe('Uploading: 25 of 40 items');
    expect(syncProgressMessage({ phase: 'connecting' })).toContain('Connecting');
    expect(syncProgressMessage({ phase: 'reading_profiles' })).toContain('Reading profiles');
    expect(syncProgressMessage({ phase: 'waiting_for_brew' })).toContain('Waiting for the brew');
    expect(syncProgressMessage({ phase: 'finishing' })).toBe('Finishing your first sync…');
  });

  it('formats missing and invalid dates safely', () => {
    expect(formatDate(null)).toBe('Not synced yet');
    expect(formatDate('not-a-date')).toBe('Not synced yet');
  });
});

describe('Sync interface', () => {
  it('switches machine details and scopes sync, address and web settings to the selected machine', async () => {
    render(<Dashboard status={multiMachineStatus} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    expect(screen.getByRole('group', { name: 'Connected machines' })).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: /Office office.local/ }));
    expect(screen.getByText('4')).toBeTruthy();
    expect(screen.getByRole('textbox', { name: 'GaggiMate hostname or local IP' }).value).toBe('office.local');
    fireEvent.click(screen.getByRole('button', { name: 'Sync now' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('sync_now', { machineId: 'office-id' }));
    fireEvent.input(screen.getByRole('textbox', { name: 'GaggiMate hostname or local IP' }), { target: { value: '192.168.1.45' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('set_machine_host', { machineId: 'office-id', host: '192.168.1.45' }));
    fireEvent.click(screen.getByRole('button', { name: 'Open Sync settings' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('open_mybrewfolio_page', { page: 'accountSync', machineId: 'office-id' }));
  });

  it('creates a named machine and connects an existing account machine', async () => {
    invoke.mockImplementation(command => {
      if (command === 'list_account_machines') return Promise.resolve([{ machineId: 'office-id', name: 'Office' }, { machineId: 'garage-id', name: 'Garage' }]);
      if (command === 'add_machine') return Promise.resolve('new-id');
      if (command === 'connect_machine') return Promise.resolve(undefined);
      if (command === 'get_autostart_status') return Promise.resolve({ enabled: true, requiresWindowsSettings: false, blockedByPolicy: false, migrationAvailable: false });
      if (command === 'get_update_status') return Promise.resolve({ kind: 'unknown' });
      return Promise.resolve(undefined);
    });
    const refresh = vi.fn().mockResolvedValue(undefined);
    render(<Dashboard status={multiMachineStatus} refresh={refresh} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    fireEvent.click(screen.getByRole('button', { name: 'Add machine' }));
    expect(screen.getByRole('group', { name: 'Machine type' })).toBeTruthy();
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('list_account_machines'));
    fireEvent.input(screen.getByRole('textbox', { name: 'New machine name' }), { target: { value: '  Patio  ' } });
    fireEvent.input(screen.getByRole('textbox', { name: 'New machine address' }), { target: { value: 'patio.local' } });
    fireEvent.click(screen.getByRole('button', { name: 'Create machine' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('add_machine', { name: 'Patio', host: 'patio.local' }));
    await vi.waitFor(() => expect(screen.getByRole('status').textContent).toBe('Machine added.'));
    fireEvent.click(screen.getByRole('button', { name: 'Add machine' }));
    fireEvent.click(screen.getByRole('radio', { name: 'Existing machine' }));
    await vi.waitFor(() => expect(screen.getByRole('option', { name: 'Garage' })).toBeTruthy());
    expect(screen.queryByRole('option', { name: 'Office' })).toBeNull();
    fireEvent.change(screen.getByRole('combobox', { name: 'Existing machine' }), { target: { value: 'garage-id' } });
    fireEvent.click(screen.getByRole('button', { name: 'Connect machine' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('connect_machine', { machineId: 'garage-id', host: 'patio.local' }));
  });

  it('selects a newly created machine after refreshing the account list', async () => {
    const newMachine = { machineId: 'new-id', name: 'Patio', machineHost: 'patio.local', syncing: false, lastSyncAt: null, lastError: null, profiles: 0, shots: 0, notes: 0, issues: [], initialSyncConfigured: false };
    const updatedStatus = { ...multiMachineStatus, machines: [...multiMachineStatus.machines, newMachine] };
    let view;
    const disconnected = vi.fn();
    const refresh = vi.fn(async () => {
      view.rerender(<Dashboard status={updatedStatus} refresh={refresh} onDisconnected={disconnected} disconnectRequestToken={0} />);
    });
    invoke.mockImplementation(command => {
      if (command === 'list_account_machines') return Promise.resolve([]);
      if (command === 'add_machine') return Promise.resolve('new-id');
      if (command === 'get_autostart_status') return Promise.resolve({ enabled: true, requiresWindowsSettings: false, blockedByPolicy: false, migrationAvailable: false });
      if (command === 'get_update_status') return Promise.resolve({ kind: 'unknown' });
      return Promise.resolve(undefined);
    });
    view = render(<Dashboard status={multiMachineStatus} refresh={refresh} onDisconnected={disconnected} disconnectRequestToken={0} />);
    fireEvent.click(screen.getByRole('button', { name: 'Add machine' }));
    await vi.waitFor(() => expect(screen.getByRole('button', { name: 'Create machine' })).toBeTruthy());
    fireEvent.input(screen.getByRole('textbox', { name: 'New machine name' }), { target: { value: 'Patio' } });
    fireEvent.input(screen.getByRole('textbox', { name: 'New machine address' }), { target: { value: 'patio.local' } });
    fireEvent.click(screen.getByRole('button', { name: 'Create machine' }));

    await vi.waitFor(() => {
      expect(screen.getByRole('button', { name: /Patio patio\.local/ }).getAttribute('aria-pressed')).toBe('true');
    });
  });

  it.each([
    ['one machine', { ...status, initialSyncConfigured: false }, { page: 'accountSync' }],
    ['multiple machines', { ...multiMachineStatus, machines: multiMachineStatus.machines.map(machine => ({ ...machine, initialSyncConfigured: false })) }, { page: 'accountSync', machineId: 'kitchen-id' }],
  ])('offers first-sync settings for %s', async (_label, dashboardStatus, expectedRequest) => {
    render(<Dashboard status={dashboardStatus} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    expect(screen.getByRole('heading', { name: 'First Sync' })).toBeTruthy();
    expect(screen.getByText(/Open Sync settings on MyBrewFolio for your first sync/)).toBeTruthy();
    expect(screen.queryByText('Last successful sync')).toBeNull();
    expect(screen.queryByRole('button', { name: 'Sync now' })).toBeNull();
    expect(screen.queryByRole('heading', { name: 'Manage Sync in MyBrewFolio' })).toBeNull();
    expect(screen.getByRole('heading', { name: 'Local connection' })).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Open Sync settings for first sync' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('open_mybrewfolio_page', expectedRequest));
  });

  it('hides the first-sync settings card after a successful sync', () => {
    render(<Dashboard status={{ ...status, lastSyncAt: '2026-09-28T10:00:00Z' }} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    expect(screen.queryByRole('region', { name: 'First sync setup' })).toBeNull();
  });

  it('shows a deferred brew even between scheduled checks and disables duplicate syncs', () => {
    render(<Dashboard status={{ ...status, syncing: false, syncProgress: { phase: 'waiting_for_brew' } }}
      refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    expect(screen.getByText(/Waiting for the brew/)).toBeTruthy();
    expect(screen.getByRole('button', { name: /First sync/ }).disabled).toBe(true);
  });

  it('shows Sync cards as soon as first sync is started in MyBrewFolio', () => {
    const view = render(<Dashboard status={{ ...status, initialSyncConfigured: false }} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    expect(screen.getByRole('heading', { name: 'First Sync' })).toBeTruthy();
    view.rerender(<Dashboard status={status} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    expect(screen.queryByRole('heading', { name: 'First Sync' })).toBeNull();
    expect(screen.getByText('Last successful sync')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Sync now' })).toBeTruthy();
    expect(screen.getByRole('heading', { name: 'Manage Sync in MyBrewFolio' })).toBeTruthy();
  });

  it('does not carry primary progress into an older secondary machine snapshot', () => {
    const progress = { phase: 'reading_history', scannedShots: 3, totalShots: 25 };
    const [kitchen, office] = multiMachineStatus.machines;
    const snapshot = { ...multiMachineStatus, syncProgress: progress,
      machines: [{ ...kitchen, syncProgress: progress }, office] };
    render(<Dashboard status={snapshot} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    expect(screen.getByRole('progressbar').value).toBe(3);
    fireEvent.click(screen.getByRole('button', { name: /Office office.local/ }));
    expect(screen.queryByRole('progressbar')).toBeNull();
    expect(screen.getByRole('button', { name: 'Sync now' }).disabled).toBe(false);
  });

  it('renames and removes only the selected machine', async () => {
    const refresh = vi.fn().mockResolvedValue(undefined);
    render(<Dashboard status={multiMachineStatus} refresh={refresh} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    fireEvent.click(screen.getByRole('button', { name: /Office office.local/ }));
    fireEvent.input(screen.getByRole('textbox', { name: 'Machine name' }), { target: { value: 'Office 2' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save name' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('rename_machine', { machineId: 'office-id', name: 'Office 2' }));
    fireEvent.click(screen.getByRole('button', { name: 'Remove machine' }));
    expect(screen.getByRole('alertdialog', { name: 'Remove machine' }).textContent).toContain('Its data stays in MyBrewFolio.');
    fireEvent.click(screen.getByRole('alertdialog', { name: 'Remove machine' }).querySelector('button.danger-action'));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('remove_machine', { machineId: 'office-id' }));
    expect(invoke).not.toHaveBeenCalledWith('disconnect_account');
  });

  it.each(['192.168.1.42', 'gaggimate-kitchen.local'])('connects with the selected machine address (%s)', async host => {
    const refresh = vi.fn();
    render(<Setup status={status} refresh={refresh} externalNotice={null} />);
    fireEvent.input(screen.getByPlaceholderText('gaggimate.local'), { target: { value: host } });
    fireEvent.input(screen.getByRole('textbox', { name: 'Machine name in MyBrewFolio' }), { target: { value: ' Kitchen ' } });
    fireEvent.click(screen.getByRole('button', { name: 'Connect MyBrewFolio' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenNthCalledWith(1, 'set_machine_host', { host }));
    expect(invoke).toHaveBeenNthCalledWith(2, 'begin_oauth', { machineName: 'Kitchen' });
  });

  it('requires a machine name before starting a new account connection', () => {
    render(<Setup status={status} refresh={vi.fn()} externalNotice={null} />);
    fireEvent.input(screen.getByRole('textbox', { name: 'Machine name in MyBrewFolio' }), { target: { value: '  ' } });
    fireEvent.click(screen.getByRole('button', { name: 'Connect MyBrewFolio' }));
    expect(screen.getByText('Enter a machine name with 1–24 characters.')).toBeTruthy();
    expect(invoke).not.toHaveBeenCalledWith('begin_oauth', expect.anything());
  });

  it('keeps the setup screen usable when connecting fails', async () => {
    invoke.mockImplementation(command => command === 'set_machine_host'
      ? Promise.reject(new Error('GaggiMate is unreachable'))
      : Promise.resolve(undefined));
    render(<Setup status={status} refresh={vi.fn()} externalNotice={{ message: 'Previous connection was removed.' }} />);
    fireEvent.click(screen.getByRole('button', { name: 'Connect MyBrewFolio' }));
    await vi.waitFor(() => expect(screen.getByText('Error: GaggiMate is unreachable')).toBeTruthy());
  });

  it.each([
    { code: 'SYNC_REAUTH_REQUIRED', message: 'Your MyBrewFolio connection needs to be renewed. Sign in again to resume syncing.' },
    { code: 'SYNC_DEVICE_REVOKED', message: 'This Sync installation was disconnected in MyBrewFolio. Sign in again to reconnect it.' },
  ])('offers a clear reconnect action for $code', async ({ code, message }) => {
    render(<Setup status={{ ...status, connected: false, lastErrorCode: code }} refresh={vi.fn()} externalNotice={null} />);
    expect(screen.getByRole('alert').textContent).toContain(message);
    fireEvent.click(screen.getByRole('button', { name: 'Sign in again' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('begin_oauth'));
    expect(invoke).not.toHaveBeenCalledWith('set_machine_host', expect.anything());
  });

  it('does not suggest signing in again for a network error', () => {
    render(<Setup status={{ ...status, connected: false, lastErrorCode: 'MYBREWFOLIO_UNREACHABLE' }} refresh={vi.fn()} externalNotice={null} />);
    expect(screen.queryByRole('alert')).toBeNull();
    expect(screen.getByRole('button', { name: 'Connect MyBrewFolio' })).toBeTruthy();
  });

  it('renders normal controls and asks before disconnecting', () => {
    render(<Dashboard status={status} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    expect(screen.getByText('10')).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Open Sync settings' })).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Disconnect account' }));
    expect(screen.getByText('Disconnect this computer?')).toBeTruthy();
  });

  it('turns off startup without showing an error when the returned state is disabled', async () => {
    invoke.mockImplementation(command => {
      if (command === 'get_autostart_status') return Promise.resolve({ enabled: true, requiresWindowsSettings: false, blockedByPolicy: false, migrationAvailable: false });
      if (command === 'set_autostart_enabled') return Promise.resolve({ enabled: false, requiresWindowsSettings: false, blockedByPolicy: false, migrationAvailable: false });
      return Promise.resolve(undefined);
    });
    render(<Dashboard status={status} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    const toggle = screen.getByRole('checkbox', { name: 'Start Sync with this computer' });
    await vi.waitFor(() => expect(toggle.checked).toBe(true));
    fireEvent.click(toggle);
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('set_autostart_enabled', { enabled: false }));
    await vi.waitFor(() => expect(toggle.disabled).toBe(false));
    expect(toggle.checked).toBe(false);
    expect(screen.queryByText(/could not (enable|disable) startup|Windows did not enable startup/i)).toBeNull();
  });

  it.each([
    { initialEnabled: true, returnedEnabled: true, message: 'Could not disable startup for Sync.' },
    { initialEnabled: false, returnedEnabled: false, message: 'Could not enable startup for Sync.' },
  ])('shows an action-specific error when startup stays $returnedEnabled after a toggle', async ({ initialEnabled, returnedEnabled, message }) => {
    invoke.mockImplementation(command => {
      if (command === 'get_autostart_status') return Promise.resolve({ enabled: initialEnabled, requiresWindowsSettings: false, blockedByPolicy: false, migrationAvailable: false });
      if (command === 'set_autostart_enabled') return Promise.resolve({ enabled: returnedEnabled, requiresWindowsSettings: false, blockedByPolicy: false, migrationAvailable: false });
      return Promise.resolve(undefined);
    });
    render(<Dashboard status={status} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    const toggle = screen.getByRole('checkbox', { name: 'Start Sync with this computer' });
    await vi.waitFor(() => expect(toggle.checked).toBe(initialEnabled));
    fireEvent.click(toggle);
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('set_autostart_enabled', { enabled: !initialEnabled }));
    await vi.waitFor(() => expect(screen.getByText(message)).toBeTruthy());
    expect(toggle.checked).toBe(returnedEnabled);
  });

  it.each([
    { requiresWindowsSettings: true, blockedByPolicy: false, message: 'Windows has disabled startup for Sync. Re-enable it in Settings > Apps > Startup.' },
    { requiresWindowsSettings: false, blockedByPolicy: true, message: 'Windows or your organization has blocked startup for Sync.' },
  ])('retains Windows-specific startup feedback when enabling is blocked', async ({ requiresWindowsSettings, blockedByPolicy, message }) => {
    invoke.mockImplementation(command => {
      if (command === 'get_autostart_status') return Promise.resolve({ enabled: false, requiresWindowsSettings: false, blockedByPolicy: false, migrationAvailable: false });
      if (command === 'set_autostart_enabled') return Promise.resolve({ enabled: false, requiresWindowsSettings, blockedByPolicy, migrationAvailable: false });
      return Promise.resolve(undefined);
    });
    render(<Dashboard status={status} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    const toggle = screen.getByRole('checkbox', { name: 'Start Sync with this computer' });
    await vi.waitFor(() => expect(toggle.checked).toBe(false));
    fireEvent.click(toggle);
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('set_autostart_enabled', { enabled: true }));
    await vi.waitFor(() => expect(screen.getAllByText(message).length).toBeGreaterThan(0));
    expect(toggle.checked).toBe(false);
  });

  it('keeps Notes activation in MyBrewFolio even when requested remotely', async () => {
    render(<Dashboard status={{ ...status, notesSyncStatus: 'activation_pending', notesSyncTargetDeviceId: 'this-device' }} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    fireEvent.click(screen.getByRole('button', { name: 'Open Sync settings' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('open_mybrewfolio_page', { page: 'accountSync' }));
    expect(invoke).not.toHaveBeenCalledWith('begin_two_way_notes_activation');
    expect(screen.queryByRole('button', { name: 'Complete resync' })).toBeNull();
  });

  it('opens first-sync preferences in MyBrewFolio and preserves update and startup feedback', async () => {
    invoke.mockImplementation(command => {
      if (command === 'get_autostart_status') return Promise.resolve({ enabled: false, requiresWindowsSettings: true, blockedByPolicy: false, migrationAvailable: true });
      if (command === 'get_hide_app_icon') return Promise.resolve(false);
      if (command === 'get_update_status') return Promise.resolve({ kind: 'available', version: '0.3.13', promptPending: true });
      if (command === 'install_update') return Promise.resolve({ kind: 'upToDate' });
      return Promise.resolve(undefined);
    });
    render(<Dashboard status={{ ...status, initialSyncConfigured: false, duplicatePolicy: 'import_all' }} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    await vi.waitFor(() => expect(screen.getByText('Update available')).toBeTruthy());
    expect(screen.getByText('Update 0.3.13 is available.')).toBeTruthy();
    expect(screen.getByText(/Windows needs a one-time confirmation/)).toBeTruthy();
    expect(screen.getByText(/Windows has disabled startup/)).toBeTruthy();
    expect(screen.getByText(/Open Sync settings on MyBrewFolio for your first sync/)).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Open Sync settings for first sync' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('open_mybrewfolio_page', { page: 'accountSync' }));
    fireEvent.click(screen.getByRole('button', { name: 'Install update' }));
    await vi.waitFor(() => expect(screen.getByText('MyBrewFolio Sync is up to date.')).toBeTruthy());
  });

  it('lets the user defer an available update until the next daily reminder', async () => {
    invoke.mockImplementation(command => {
      if (command === 'get_autostart_status') return Promise.resolve({ enabled: true, requiresWindowsSettings: false, blockedByPolicy: false, migrationAvailable: false });
      if (command === 'get_hide_app_icon') return Promise.resolve(false);
      if (command === 'get_update_status') return Promise.resolve({ kind: 'available', version: '0.4.3', promptPending: true });
      if (command === 'dismiss_update') return Promise.resolve({ kind: 'available', version: '0.4.3', promptPending: false });
      return Promise.resolve(undefined);
    });
    render(<Dashboard status={status} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    await vi.waitFor(() => expect(screen.getByRole('alertdialog', { name: 'Update available' })).toBeTruthy());
    fireEvent.click(screen.getByRole('button', { name: 'Later' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('dismiss_update'));
    await vi.waitFor(() => expect(screen.queryByRole('alertdialog', { name: 'Update available' })).toBeNull());
    expect(screen.getByText('Update 0.4.3 is available.')).toBeTruthy();
  });

  it('offers a restart after installation and explains a deferred restart', async () => {
    invoke.mockImplementation(command => {
      if (command === 'get_autostart_status') return Promise.resolve({ enabled: true, requiresWindowsSettings: false, blockedByPolicy: false, migrationAvailable: false });
      if (command === 'get_hide_app_icon') return Promise.resolve(false);
      if (command === 'get_update_status') return Promise.resolve({ kind: 'available', version: '0.4.3', promptPending: true });
      if (command === 'install_update') return Promise.resolve({ kind: 'installed', version: '0.4.3', restartRequested: false, restartWaitingForSync: false });
      if (command === 'restart_after_update') return Promise.resolve({ kind: 'installed', version: '0.4.3', restartRequested: true, restartWaitingForSync: true });
      return Promise.resolve(undefined);
    });
    render(<Dashboard status={{ ...status, syncing: true }} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    await vi.waitFor(() => expect(screen.getByRole('button', { name: 'Install update' })).toBeTruthy());
    fireEvent.click(screen.getByRole('button', { name: 'Install update' }));
    await vi.waitFor(() => expect(screen.getByRole('alertdialog', { name: 'Update installed' })).toBeTruthy());
    fireEvent.click(screen.getByRole('button', { name: 'Restart Sync' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('restart_after_update'));
    await vi.waitFor(() => expect(screen.getByText('Restarting after the current synchronization finishes.')).toBeTruthy());
  });

  it('keeps Microsoft Store updates outside the custom updater flow', async () => {
    invoke.mockImplementation(command => {
      if (command === 'get_autostart_status') return Promise.resolve({ enabled: true, requiresWindowsSettings: false, blockedByPolicy: false, migrationAvailable: false });
      if (command === 'get_hide_app_icon') return Promise.resolve(false);
      if (command === 'get_update_status') return Promise.resolve({ kind: 'storeManaged' });
      return Promise.resolve(undefined);
    });
    render(<Dashboard status={status} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    await vi.waitFor(() => expect(screen.getByText('Updates are managed by Microsoft Store.')).toBeTruthy());
    expect(screen.queryByRole('alertdialog', { name: 'Update available' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Check for updates' })).toBeNull();
  });

  it('shows an English status message rather than an updater error', async () => {
    invoke.mockImplementation(command => {
      if (command === 'get_autostart_status') return Promise.resolve({ enabled: true, requiresWindowsSettings: false, blockedByPolicy: false, migrationAvailable: false });
      if (command === 'get_hide_app_icon') return Promise.resolve(false);
      if (command === 'get_update_status') return Promise.resolve({ kind: 'unknown' });
      if (command === 'check_update') return Promise.reject(new Error('updater metadata failed'));
      return Promise.resolve(undefined);
    });
    render(<Dashboard status={status} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    await vi.waitFor(() => expect(screen.getByRole('button', { name: 'Check for updates' })).toBeTruthy());
    fireEvent.click(screen.getByRole('button', { name: 'Check for updates' }));
    await vi.waitFor(() => expect(screen.getByText('Unable to check for updates. Sync will try again later.')).toBeTruthy());
    expect(screen.queryByText(/updater metadata failed/)).toBeNull();
  });

  it('shows successful sync, machine address, app icon and help interactions', async () => {
    render(<Dashboard status={status} refresh={vi.fn()} onDisconnected={vi.fn()} disconnectRequestToken={0} />);
    await vi.waitFor(() => expect(screen.getByText('Installed version 0.3.12')).toBeTruthy());
    fireEvent.click(screen.getByRole('button', { name: 'Sync now' }));
    await vi.waitFor(() => expect(screen.getByText('Synchronization completed.')).toBeTruthy());
    const hostField = screen.getByRole('textbox', { name: 'GaggiMate hostname or local IP' });
    fireEvent.input(hostField, { target: { value: '192.168.1.44' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('set_machine_host', { host: '192.168.1.44' }));
    await vi.waitFor(() => expect(screen.getByText('Machine address saved.')).toBeTruthy());
    fireEvent.click(screen.getByRole('checkbox', { name: 'Hide app icon from Dock or taskbar' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('set_hide_app_icon', { hidden: true }));
    await vi.waitFor(() => expect(screen.getByText('App icon hidden. Use the menu bar or tray icon to open Sync.')).toBeTruthy());
    fireEvent.click(screen.getByRole('button', { name: 'Support' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('open_mybrewfolio_page', { page: 'syncHelp' }));
  });

  it('refreshes the app and requests a global sync from the tray with multiple machines', async () => {
    invoke.mockImplementation(command => {
      if (command === 'get_status') return Promise.resolve(multiMachineStatus);
      if (command === 'get_autostart_status') return Promise.resolve({ enabled: true, requiresWindowsSettings: false, blockedByPolicy: false, migrationAvailable: false });
      if (command === 'get_hide_app_icon') return Promise.resolve(false);
      if (command === 'check_update') return Promise.resolve('up-to-date');
      return Promise.resolve(undefined);
    });
    render(<App />);
    await vi.waitFor(() => expect(screen.getByRole('button', { name: /Office office.local/ })).toBeTruthy());
    await vi.waitFor(() => expect(handlers['sync-requested']).toBeTypeOf('function'));
    handlers['sync-requested']();
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('sync_now'));
    handlers['disconnect-confirmation-requested']();
    await vi.waitFor(() => expect(screen.getByText('Disconnect this computer?')).toBeTruthy());
  });

  it.each(['mybrewfolio-sync://', 'mybrewfolio-sync-dev://'])(
    'passes the %s OAuth deep link to the native verifier', async scheme => {
      const callback = `${scheme}oauth/callback?code=example`;
      getCurrent.mockResolvedValue([callback]);
      invoke.mockImplementation(command => {
        if (command === 'get_status') return Promise.resolve({ ...status, connected: false });
        if (command === 'complete_oauth') return Promise.reject(new Error('Authorization was cancelled'));
        return Promise.resolve(undefined);
      });
      render(<App />);
      await vi.waitFor(() => expect(screen.getByText('MyBrewFolio could not finish connecting this installation: Error: Authorization was cancelled')).toBeTruthy());
      expect(invoke).toHaveBeenCalledWith('complete_oauth', { callbackUrl: callback });
    });

  it('continues to the current OAuth link when native verification ignores an earlier one', async () => {
    const earlier = 'mybrewfolio-sync://oauth/callback?code=earlier';
    const current = 'mybrewfolio-sync://oauth/callback?code=current';
    getCurrent.mockResolvedValue([earlier, current]);
    invoke.mockImplementation((command, args) => {
      if (command === 'get_status') return Promise.resolve({ ...status, connected: false });
      if (command === 'complete_oauth') return Promise.resolve(args.callbackUrl === current);
      return Promise.resolve(undefined);
    });
    render(<App />);
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('complete_oauth', { callbackUrl: current }));
    expect(invoke).toHaveBeenCalledWith('complete_oauth', { callbackUrl: earlier });
    expect(screen.queryByText(/could not finish connecting this installation/)).toBeNull();
  });

  it('explains when a local disconnect cannot remove credentials', async () => {
    let refreshCount = 0;
    invoke.mockImplementation(command => {
      if (command === 'get_status') {
        refreshCount += 1;
        return Promise.resolve(refreshCount === 1 ? status : { ...status, connected: false });
      }
      if (command === 'get_autostart_status') return Promise.resolve({ enabled: true, requiresWindowsSettings: false, blockedByPolicy: false, migrationAvailable: false });
      if (command === 'get_hide_app_icon') return Promise.resolve(false);
      if (command === 'check_update') return Promise.resolve('up-to-date');
      if (command === 'disconnect_account') return Promise.resolve({ credentialsRemoved: false, serverRevoked: false });
      return Promise.resolve(undefined);
    });
    render(<App />);
    await vi.waitFor(() => expect(screen.getByRole('button', { name: 'Disconnect account' })).toBeTruthy());
    fireEvent.click(screen.getByRole('button', { name: 'Disconnect account' }));
    fireEvent.click(screen.getByRole('button', { name: 'Disconnect' }));
    await vi.waitFor(() => expect(screen.getByText('Disconnected, but the stored sign-in could not be removed.')).toBeTruthy());
    fireEvent.click(screen.getByRole('button', { name: 'Get help' }));
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('open_mybrewfolio_page', { page: 'syncHelp' }));
  });
});
