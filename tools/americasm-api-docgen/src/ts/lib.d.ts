// The `lib` table that `@americasm-lib/init.lua` adds to a resource.

interface AmericasmLibCallback {
  /** Server: answers a callback that clients send. */
  register(this: void, name: string, handler: (this: void, source: number, ...args: any[]) => any): void;
  /**
   * Client: asks the server and waits up to 10 seconds for the answer. Call it inside a thread.
   * Returns `result, true`, or `nil, error` (the error text, or "server busy"). To choose the
   * timeout use `awaitWithTimeout`: an extra number here is sent to the server as the first
   * callback argument.
   */
  await(this: void, name: string, ...args: any[]): LuaMultiReturn<[any, true] | [undefined, string]>;
  /** Client: like `await`, with the wait in milliseconds (`nil` means 10000). Same results. */
  awaitWithTimeout(
    this: void,
    name: string,
    timeoutMs: number | undefined,
    ...args: any[]
  ): LuaMultiReturn<[any, true] | [undefined, string]>;
  /** Client: asks the server and passes the answer to `callback`. */
  trigger(this: void, name: string, callback: (this: void, ...args: any[]) => void, ...args: any[]): void;
}

interface AmericasmZoneHandle {
  readonly id: number;
  readonly kind: 'sphere' | 'box' | 'poly';
  contains(x: number, y: number, z: number): boolean;
  /** Removes the zone and runs `onExit` if the player was inside. `false` if it was already removed. */
  remove(): boolean;
}

interface AmericasmLibZones {
  sphere(this: void, opts: Record<string, any>): AmericasmZoneHandle;
  box(this: void, opts: Record<string, any>): AmericasmZoneHandle;
  poly(this: void, opts: Record<string, any>): AmericasmZoneHandle;
  /** The zones that contain the point (the player's position without arguments), after running enter, inside and exit handlers. */
  step(this: void, x?: number, y?: number, z?: number): AmericasmZoneHandle[];
  /** Same as `step`. */
  tick(this: void, x?: number, y?: number, z?: number): AmericasmZoneHandle[];
  /** The zones that contain the point, without running any handler. */
  queryPoint(this: void, x: number, y: number, z: number): AmericasmZoneHandle[];
  /** The number of zones that exist. */
  count(this: void): number;
  /** The zones that exist, by id. */
  getActive(this: void): LuaTable<number, AmericasmZoneHandle>;
  /** Removes every zone. */
  clear(this: void): void;
}

interface AmericasmLibTarget {
  addSphereZone(this: void, opts: Record<string, any>): number;
  addBoxZone(this: void, opts: Record<string, any>): number;
  addLocalPoint(this: void, opts: Record<string, any>): number;
  removeZone(this: void, id: number): boolean;
  step(
    this: void,
    px?: number,
    py?: number,
    pz?: number
  ): LuaMultiReturn<[Record<string, any> | undefined, number | undefined, Record<string, any> | undefined]>;
  getZones(this: void): LuaTable<number, Record<string, any>>;
  clear(this: void): void;
}

type AmericasmLibFunctions = Record<string, (this: void, ...args: any[]) => any>;

interface AmericasmLib {
  readonly version: string;
  readonly callback: AmericasmLibCallback;
  readonly zones: AmericasmLibZones;
  readonly target: AmericasmLibTarget;
  readonly math: AmericasmLibFunctions;
  readonly table: AmericasmLibFunctions;
  readonly cache: Record<string, any>;
  readonly blips: AmericasmLibFunctions;
  readonly markers: AmericasmLibFunctions;
  notify(this: void, optsOrText: string | Record<string, any>, target?: number): boolean;
  showTextUI(this: void, text: string, opts?: Record<string, any>): boolean;
  hideTextUI(this: void): boolean;
  isTextUIOpen(this: void): LuaMultiReturn<[boolean, string | undefined]>;
  registerContext(this: void, context: Record<string, any>): boolean;
  showContext(this: void, id: string): boolean;
  hideContext(this: void, invokeExit?: boolean): boolean;
  getOpenContextMenu(this: void): string | undefined;
  progressBar(this: void, opts: Record<string, any>): number;
  progressActive(this: void): boolean;
  cancelProgress(this: void): boolean;
  skillCheck(
    this: void,
    difficulty: string | Record<string, any>,
    inputs?: Record<string, any> | ((this: void, passed: boolean) => void),
    cb?: (this: void, passed: boolean) => void
  ): number;
  skillCheckActive(this: void): boolean;
  cancelSkillCheck(this: void): boolean;
  inputDialog(
    this: void,
    heading: string,
    rows: Record<string, any>[],
    optsOrCb?: Record<string, any> | ((this: void, values: any[] | undefined) => void)
  ): number;
  closeInputDialog(this: void): boolean;
  [name: string]: any;
}

declare const lib: AmericasmLib;
