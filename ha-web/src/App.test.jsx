// SPDX-License-Identifier: GPL-3.0-or-later
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/preact';
import { App } from './App.jsx';
import { approvalLink, pairingLink, request } from './api.js';
const status = { connected: true, machines: [] };
const reply = body => Promise.resolve({ ok: true, json: async () => body });
beforeEach(() => vi.stubGlobal('fetch', vi.fn((url) => reply(url === './api/machines' ? { machines: [{ id: 'existing-id', name: 'Kitchen' }] } : { status, setup: { state: 'machine_selection' }, csrfToken: 'csrf', version: '0.6.6' }))));
afterEach(() => { cleanup(); vi.unstubAllGlobals(); });
describe('Home Assistant setup', () => {
  it('opens the cloud pairing page in another tab without exposing credentials', async () => {
    fetch.mockImplementation(() => reply({ status: { connected: false, machines: [] }, setup: { state: 'pairing', verificationUrl: 'https://mybrewfolio.com/v1/sync/device-auth/authorize?user_code=abc' }, csrfToken: 'csrf' }));
    render(<App />);
    const link = await screen.findByRole('link', { name: 'Connect MyBrewFolio ↗' });
    expect(link.target).toBe('_blank');
    expect(link.href).toContain('user_code=abc');
    expect(screen.queryByText('Connect a machine')).toBeNull();
  });
  it('opens the installation approval page in another tab when a revoked account requires approval', async () => {
    const code = 'a'.repeat(48);
    const url = `https://mybrewfolio.com/account/sync/installations#approval=${code}`;
    fetch.mockImplementation(() => reply({ status: { connected: false, machines: [] }, setup: { state: 'approval', approvalUrl: url }, csrfToken: 'csrf' }));
    render(<App />);
    expect(await screen.findByRole('heading', { name: 'Approve this installation' })).toBeTruthy();
    const link = screen.getByRole('link', { name: 'Approve installation ↗' });
    expect(link.target).toBe('_blank');
    expect(link.href).toBe(url);
    expect(screen.queryByText('Connect a machine')).toBeNull();
  });
  it('withholds invalid installation approval links instead of rendering an unsafe href', async () => {
    fetch.mockImplementation(() => reply({ status: { connected: false, machines: [] }, setup: { state: 'approval', approvalUrl: 'https://mybrewfolio.com/account/sync/installations#approval=short' }, csrfToken: 'csrf' }));
    render(<App />);
    expect(await screen.findByText('Waiting for a valid approval link…')).toBeTruthy();
    expect(screen.queryByRole('link', { name: /Approve installation/ })).toBeNull();
  });
  it('connects an existing machine with a deliberate choice and a local address', async () => {
    render(<App />);
    await screen.findByRole('option', { name: 'Kitchen' });
    fireEvent.change(screen.getByLabelText('Account machine'), { target: { value: 'existing-id' } });
    fireEvent.input(screen.getByLabelText('Local address'), { target: { value: '192.168.1.42' } });
    fireEvent.click(screen.getByRole('button', { name: 'Connect machine' }));
    await waitFor(() => expect(fetch).toHaveBeenCalledWith('./api/action', expect.objectContaining({
      headers: expect.objectContaining({ 'X-MyBrewFolio-CSRF': 'csrf' }),
      body: JSON.stringify({ action: 'connectMachine', machineId: 'existing-id', host: '192.168.1.42' }),
    })));
  });
  it.each(['gaggimate.local', 'gaggimate-office.local'])('allows a new machine for an empty account (%s)', async host => {
    render(<App />);
    await screen.findByLabelText('Machine selection');
    fireEvent.change(screen.getByLabelText('Machine selection'), { target: { value: 'new' } });
    fireEvent.input(screen.getByLabelText('New machine name'), { target: { value: 'Office' } });
    fireEvent.input(screen.getByLabelText('Local address'), { target: { value: host } });
    fireEvent.click(screen.getByRole('button', { name: 'Connect machine' }));
    await waitFor(() => expect(fetch).toHaveBeenCalledWith('./api/action', expect.objectContaining({ body: JSON.stringify({ action: 'addMachine', name: 'Office', host }) })));
  });
  it('shows progress for the selected machine and links directly to its settings', async () => {
    const machine = { machineId: 'office', name: 'Office', initialSyncConfigured: true, machineHost: 'office.local',
      syncProgress: { phase: 'reading_history', scannedShots: 2, totalShots: 8 } };
    fetch.mockImplementation(url => reply(url === './api/machines' ? { machines: [] } :
      { status: { connected: true, machines: [machine] }, setup: { state: 'ready' }, csrfToken: 'csrf' }));
    render(<App />);
    expect(await screen.findByText('Reading history: 2 of 8 brews')).toBeTruthy();
    expect(screen.getByRole('progressbar').value).toBe(2);
    expect(screen.getByRole('link', { name: /Sync settings in MyBrewFolio/ }).href).toContain('?machine=office');
  });
  it('requires confirmation before disconnecting the account', async () => {
    render(<App />);
    fireEvent.click(await screen.findByRole('button', { name: 'Disconnect account' }));
    expect(fetch.mock.calls.some(([, options]) => options.body)).toBe(false);
    fireEvent.click(screen.getByRole('button', { name: 'Confirm disconnect' }));
    await waitFor(() => expect(fetch).toHaveBeenCalledWith('./api/action', expect.objectContaining({ body: JSON.stringify({ action: 'disconnect', confirm: true }) })));
  });
  it('displays registration failures instead of claiming the installation is ready', async () => {
    fetch.mockImplementation(() => reply({ status, setup: { state: 'error', error: 'Registration unavailable' }, csrfToken: 'csrf' }));
    render(<App />);
    await screen.findByText(/Registration unavailable/);
    expect(screen.queryByText('Connect a machine')).toBeNull();
  });
  it('displays actionable HTTP failures', async () => {
    fetch.mockResolvedValue({ ok: false, status: 403, json: async () => ({}) });
    await expect(request('status')).rejects.toThrow(/Reload this page/);
  });
  it('shows multiple machines and keeps edits and confirmed removal scoped to the chosen one', async () => {
    let machines = [
      { machineId: 'kitchen-id', name: 'Kitchen', machineHost: '192.168.1.41', machineReachable: false, initialSyncConfigured: false, lastError: 'Machine is offline', shots: 5, profiles: 2, notes: 3 },
      { machineId: 'office-id', name: 'Office', machineHost: '192.168.1.42', machineReachable: true, initialSyncConfigured: true, shots: 10, profiles: 3, notes: 4 },
    ];
    fetch.mockImplementation((url, options) => {
      if (url === './api/action') {
        const body = JSON.parse(options.body);
        machines = body.action === 'removeMachine' ? machines.filter(machine => machine.machineId !== body.machineId)
          : machines.map(machine => machine.machineId === body.machineId ? { ...machine, ...(body.name ? { name: body.name } : {}), ...(body.host ? { machineHost: body.host } : {}) } : machine);
        return reply({ ok: true });
      }
      return reply(url === './api/machines' ? { machines: [] } : { status: { connected: true, machines }, setup: { state: 'ready' }, csrfToken: 'csrf' });
    });
    render(<App />);
    const office = within((await screen.findByRole('heading', { name: 'Office' })).closest('section'));
    expect(screen.getByText('Machine is offline')).toBeTruthy();
    expect(screen.getByText(/Choose your import preference/)).toBeTruthy();
    fireEvent.input(office.getByLabelText('Machine name'), { target: { value: 'Work' } });
    fireEvent.click(office.getByRole('button', { name: 'Save name' }));
    await screen.findByRole('heading', { name: 'Work' });
    fireEvent.input(office.getByLabelText('Local address'), { target: { value: '192.168.1.43' } });
    await waitFor(() => expect(office.getByRole('button', { name: 'Save address' }).disabled).toBe(false));
    fireEvent.click(office.getByRole('button', { name: 'Save address' }));
    await waitFor(() => expect(machines[1].machineHost).toBe('192.168.1.43'));
    await waitFor(() => expect(office.getByRole('button', { name: 'Remove connection' }).disabled).toBe(false));
    fireEvent.click(office.getByRole('button', { name: 'Remove connection' }));
    fireEvent.click(office.getByRole('button', { name: 'Cancel' }));
    expect(machines).toHaveLength(2);
    fireEvent.click(office.getByRole('button', { name: 'Remove connection' }));
    fireEvent.click(office.getByRole('button', { name: 'Confirm removal' }));
    await waitFor(() => expect(screen.queryByRole('heading', { name: 'Work' })).toBeNull());
    expect(machines[0].name).toBe('Kitchen');
    expect(machines[0].machineHost).toBe('192.168.1.41');
    expect(fetch).toHaveBeenCalledWith('./api/action', expect.objectContaining({ body: JSON.stringify({ action: 'removeMachine', machineId: 'office-id', confirm: true }) }));
  });

  it('allows only the exact production cloud pairing endpoint', () => {
    expect(pairingLink('https://mybrewfolio.com/v1/sync/device-auth/authorize?user_code=abc')).toContain('user_code=abc');
    for (const url of ['javascript:alert(1)', 'https://evil.test/v1/sync/device-auth/authorize', 'https://mybrewfolio.com.evil.test/v1/sync/device-auth/authorize', 'https://mybrewfolio.com/other', 'http://mybrewfolio.com/v1/sync/device-auth/authorize']) expect(pairingLink(url)).toBeNull();
  });

  it('allows only the exact production cloud installation approval endpoint', () => {
    const valid = `https://mybrewfolio.com/account/sync/installations#approval=${'a1b2c3d4'.repeat(6)}`;
    expect(approvalLink(valid)).toBe(valid);
    for (const url of [
      'javascript:alert(1)',
      `https://evil.test/account/sync/installations#approval=${'a'.repeat(48)}`,
      `https://mybrewfolio.com.evil.test/account/sync/installations#approval=${'a'.repeat(48)}`,
      `http://mybrewfolio.com/account/sync/installations#approval=${'a'.repeat(48)}`,
      `https://user:pass@mybrewfolio.com/account/sync/installations#approval=${'a'.repeat(48)}`,
      `https://mybrewfolio.com/account/sync/installations?foo=1#approval=${'a'.repeat(48)}`,
      `https://mybrewfolio.com/account/sync/installations?#approval=${'a'.repeat(48)}`,
      `https://mybrewfolio.com/account/sync/installations#approval=${'a'.repeat(47)}`,
      `https://mybrewfolio.com/account/sync/installations#approval=${'g'.repeat(48)}`,
      'https://mybrewfolio.com/account/sync/installations',
      'https://mybrewfolio.com/v1/sync/device-auth/authorize?user_code=abc',
    ]) expect(approvalLink(url)).toBeNull();
  });
});
