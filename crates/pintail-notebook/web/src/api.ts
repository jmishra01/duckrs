// The notebook server's API. The token comes once in the URL the terminal prints (`?token=`); it is kept in
// sessionStorage, taken out of the address bar, and sent as a bearer token on every request.

const KEY = 'pintail-notebook-token';

function takeToken(): string | null {
  const url = new URL(window.location.href);
  const fromUrl = url.searchParams.get('token');
  if (fromUrl) {
    try {
      sessionStorage.setItem(KEY, fromUrl);
    } catch {
      // storage refused: the token still works for this page load
    }
    url.searchParams.delete('token');
    window.history.replaceState(null, '', url.pathname + url.search + url.hash);
    return fromUrl;
  }
  try {
    return sessionStorage.getItem(KEY);
  } catch {
    return null;
  }
}

const token = takeToken();

export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

async function call<T>(path: string, init: RequestInit = {}): Promise<T> {
  if (!token) throw new ApiError(401, 'Open the link printed in the terminal; it carries the token.');
  const response = await fetch(`/api${path}`, {
    ...init,
    headers: { ...init.headers, Authorization: `Bearer ${token}` },
  });
  const body = await response.json().catch(() => ({}));
  if (!response.ok) throw new ApiError(response.status, body.error ?? response.statusText);
  return body as T;
}

export interface Info {
  database: string;
  read_only: boolean;
  version: string;
}

export const info = () => call<Info>('/info');
