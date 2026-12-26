// Execution limits shared by the private in-post .cer sandbox runner and check-forum.mjs.
export const playgroundOptions = [
  '--no-io', '--json', '--timeout-ms', '2800', '--memory-bytes', '16777216',
  '--output-bytes', '8192', '--max-depth', '128', '--max-actors', '32',
  '--workers', '2', '--mailbox-capacity', '64'
];
