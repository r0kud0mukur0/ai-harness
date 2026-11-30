// Google sign-in with PKCE. The server is both the OIDC client and the
// authorization server for the web app, so the browser only sees short-lived
// Harness codes.

import { request } from './api.js';
import { browserName } from './ui.js';

const STORAGE_KEY = 'harness.oauth';

function base64url(bytes) {
  let binary = '';
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

function randomBytes(length) {
  const bytes = new Uint8Array(length);
  crypto.getRandomValues(bytes);
  return bytes;
}

function readSaved() {
  try {
    const raw = sessionStorage.getItem(STORAGE_KEY);
    if (!raw) return null;
    const saved = JSON.parse(raw);
    if (!saved || typeof saved.verifier !== 'string' || typeof saved.state !== 'string') return null;
    return saved;
  } catch {
    return null;
  }
}

function errorMessage(code, description) {
  switch (code) {
    case 'access_denied':
      return 'This Google account is not allowed to sign in.';
    case 'invite_required':
      return 'No Harness account for this Google account yet. Ask for an invite, then use “Have an invite?” and Continue with Google.';
    case 'account_disabled':
      return 'This account is disabled.';
    case 'pending_approval':
      return 'Your account is waiting for an admin to approve it.';
    default:
      return description || 'Google sign-in failed.';
  }
}

export async function googleAvailable() {
  try {
    const providers = await request('/v1/auth/providers');
    return providers?.google === true;
  } catch {
    return false;
  }
}

export async function startGoogleSignIn({ invite } = {}) {
  const verifier = base64url(randomBytes(64));
  const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(verifier));
  const challenge = base64url(new Uint8Array(digest));
  const state = base64url(randomBytes(32));

  sessionStorage.setItem(STORAGE_KEY, JSON.stringify({ verifier, state, createdAt: Date.now() }));

  const params = new URLSearchParams({
    provider: 'google',
    client_id: 'web',
    redirect_uri: '/',
    state,
    code_challenge: challenge,
    code_challenge_method: 'S256',
    device_name: `Web – ${browserName()}`,
  });
  if (invite) params.set('invite', invite);

  window.location.assign(`/oauth/authorize?${params.toString()}`);
}

export async function completeGoogleSignIn() {
  const params = new URLSearchParams(location.search);
  const code = params.get('code');
  const error = params.get('error');
  if (!code && !error) return null;

  const saved = readSaved();
  if (!saved) return null;

  history.replaceState(null, '', location.pathname + location.hash);

  try {
    if (params.get('state') !== saved.state) {
      throw new Error('Sign-in was interrupted, please try again');
    }
    if (error) throw new Error(errorMessage(error, params.get('error_description')));

    return await request('/v1/auth/token', {
      method: 'POST',
      body: {
        grant_type: 'authorization_code',
        code,
        code_verifier: saved.verifier,
        redirect_uri: '/',
      },
    });
  } finally {
    sessionStorage.removeItem(STORAGE_KEY);
  }
}
