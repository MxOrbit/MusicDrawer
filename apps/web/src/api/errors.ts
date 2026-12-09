export class ApiError extends Error {
  readonly status: number;
  readonly code: string | null;

  constructor(status: number, code: string | null, message: string) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.code = code;
  }
}

function readString(body: unknown, key: string): string | null {
  if (typeof body !== 'object' || body === null) {
    return null;
  }
  const value = (body as Record<string, unknown>)[key];
  return typeof value === 'string' && value.length > 0 ? value : null;
}

export function apiErrorFrom(status: number, body: unknown): ApiError {
  const code = readString(body, 'code') ?? readString(body, 'reason') ?? readString(body, 'error');
  const message = readString(body, 'message') ?? code ?? `HTTP ${status}`;
  return new ApiError(status, code, message);
}
