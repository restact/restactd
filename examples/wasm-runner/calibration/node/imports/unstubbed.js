// Imports no calibration verb calls: any call is a driver bug, so it throws.
const refuse = (name) => () => { throw new Error(`calibration stub: ${name} was called`); };
const family = (iface, names) => Object.fromEntries(names.map((n) => [n, refuse(`${iface}.${n}`)]));
export const event = family('event', ['publish', 'publishEphemeral']);
export const identity = family('identity', ['actor', 'claim', 'groups', 'invoker', 'isAnonymous', 'roles', 'scopes', 'subject', 'subjectKind']);
export const llm = family('llm', ['complete']);
export const request = family('request', ['header', 'method', 'query', 'queryAll']);
export const response = family('response', ['setContentType', 'setHeader', 'setStatus']);
export const object = family('object', ['delete', 'deleteAt', 'get', 'getAt', 'getBytes', 'getBytesAt', 'getManyAt', 'path', 'query', 'querySelect', 'remove', 'removeAt', 'removeAtIf', 'removeBytes', 'removeBytesAt', 'set', 'setAt', 'setAtIf', 'setBytes', 'setBytesAt', 'setSubject', 'setSubjectAt', 'shape', 'shapeAt', 'updateAt', 'updateAtIf']);
