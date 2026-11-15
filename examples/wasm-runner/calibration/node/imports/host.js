// The host log import, to stderr so a driver's stdout stays the JSON it prints.
export const log = (level, message) => console.error(`[inner-log ${level}] ${message}`);
