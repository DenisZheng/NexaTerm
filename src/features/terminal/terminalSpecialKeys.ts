export const sshSpecialKeys = { interrupt: "\x03", suspend: "\x1a", eof: "\x04" } as const;
export type SshSpecialKey = keyof typeof sshSpecialKeys;
