// The host log import, to stderr so a driver's stdout stays the JSON it prints.
export const log = (level, message) => console.error(`[inner-log ${level}] ${message}`);
// No calibration verb calls it: a call is a driver bug, so it throws.
export const apiRoot = () => { throw new Error('calibration stub: host.apiRoot was called'); };
