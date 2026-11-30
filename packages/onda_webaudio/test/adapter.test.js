import assert from "node:assert/strict";
import test from "node:test";

import {
  PROCESSOR_ABI_VERSION,
  PROCESSOR_ARTIFACT_FORMAT_VERSION,
  PROCESSOR_BEGIN_BLOCK,
  PROCESSOR_END_BLOCK,
  PROCESSOR_EXECUTION_OK,
  PROCESSOR_EXECUTION_INPUT_REJECTED,
  PROCESSOR_EXECUTION_RUNTIME_SAFETY_FAILURE,
  PROCESSOR_FULL_BLOCK,
  PROCESSOR_INIT_FULL,
  PROCESSOR_INIT_PRESERVE_PINNED,
  PROCESSOR_SNAPSHOT_FORMAT_VERSION,
} from "@onda-lang/processor-abi";

import {
  ONDA_AUDIO_WORKLET_PROCESSOR_NAME,
  ONDA_INIT_FULL,
  ONDA_INIT_PRESERVE_PINNED,
  OndaAudioProcessor,
  OndaExecutionError,
  PROCESSOR_EXECUTION_INPUT_REJECTED as WEBAUDIO_EXECUTION_INPUT_REJECTED,
  PROCESSOR_EXECUTION_OK as WEBAUDIO_EXECUTION_OK,
  PROCESSOR_EXECUTION_RUNTIME_SAFETY_FAILURE as WEBAUDIO_RUNTIME_SAFETY_FAILURE,
  compileOndaProcessorModule,
  createOndaAudioProcessor,
  createOndaAudioProcessorInitialized,
  ondaAudioWorkletNodeOptions,
} from "../src/index.js";
import {
  EXECUTION_OPERATION_INIT,
  EXECUTION_OPERATION_PROCESS,
  createExecutionOutputRing,
  openExecutionOutputRing,
  writeExecutionOutputRing,
} from "../src/execution-output-ring.js";
import {
  PROCESSOR_BEGIN_BLOCK as WORKLET_BEGIN_BLOCK,
  PROCESSOR_END_BLOCK as WORKLET_END_BLOCK,
  PROCESSOR_EXECUTION_OK as WORKLET_EXECUTION_OK,
  PROCESSOR_EXECUTION_INPUT_REJECTED as WORKLET_EXECUTION_INPUT_REJECTED,
  PROCESSOR_EXECUTION_RUNTIME_SAFETY_FAILURE as WORKLET_RUNTIME_SAFETY_FAILURE,
  PROCESSOR_FULL_BLOCK as WORKLET_FULL_BLOCK,
  PROCESSOR_INIT_FULL as WORKLET_INIT_FULL,
  PROCESSOR_INIT_PRESERVE_PINNED as WORKLET_INIT_PRESERVE_PINNED,
} from "../src/processor-constants.js";

const FIXTURE_MIR_SCHEMA_VERSION = 6;

function artifact() {
  const port = (name, arrayLen) => ({
    name,
    type_repr: arrayLen === 1 ? "f32" : `f32[${arrayLen}]`,
    scalar: "f32",
    array_len: arrayLen,
    element_size_bytes: 4,
    slot_offset: 0,
    byte_offset: null,
    state_byte_offset: null,
    byte_size: arrayLen * 4,
    default_reprs: null,
    range_min_repr: null,
    range_max_repr: null,
    param_control: null,
  });
  return {
    wasm: new Uint8Array([
      0, 97, 115, 109, 1, 0, 0, 0,
      1, 4, 1, 96, 0, 0,
      3, 3, 2, 0, 0,
      5, 3, 1, 0, 1,
      6, 7, 1, 127, 0, 65, 128, 8, 11,
      7, 61, 4,
      6, 109, 101, 109, 111, 114, 121, 2, 0,
      11, 95, 95, 104, 101, 97, 112, 95, 98, 97, 115, 101, 3, 0,
      19, 111, 110, 100, 97, 95, 112, 114, 111, 99, 101, 115, 115, 111, 114, 95, 105, 110, 105, 116, 0, 0,
      12, 111, 110, 100, 97, 95, 112, 114, 111, 99, 101, 115, 115, 0, 1,
      10, 7, 2, 2, 0, 11, 2, 0, 11,
    ]),
    metadata: {
      format: "onda-processor",
      format_version: PROCESSOR_ARTIFACT_FORMAT_VERSION,
      abi_version: PROCESSOR_ABI_VERSION,
      artifact_kind: "webassembly_module",
      backend: "test",
      mir_schema_version: FIXTURE_MIR_SCHEMA_VERSION,
      integration: {
        required_symbols: ["memory", "__heap_base", "onda_processor_init", "onda_process"],
        one_processor_per_artifact: true,
        profile: {
          kind: "core_webassembly_module",
          imports: [],
          memory_export: "memory",
          heap_base_export: "__heap_base",
        },
      },
      target: {
        triple: "wasm32-unknown-unknown",
        cpu: "generic",
        features: "",
        reloc_model: "static",
        code_model: "default",
        opt_level: "4",
        abi_name: null,
        data_layout: "e-m:e-p:32:32-i64:64-n32:64-S128",
        byte_order: "little_endian",
        pointer_model: "linear_memory_offset",
        pointer_width_bits: 32,
        calling_convention: "core-wasm",
      },
      compile: { sample_rate: 48_000, block_size: 128, fast_math: false },
      runtime: {
        state_size_bytes: 0,
        state_align_bytes: 1,
        param_size_bytes: 0,
        param_align_bytes: 1,
        snapshot_size_bytes: 0,
        state_initialization: "zeroed",
        snapshot_format_version: PROCESSOR_SNAPSHOT_FORMAT_VERSION,
        snapshot_byte_order: "little_endian",
        snapshot_restore_base: "post_init_physical_state_image",
        requires_full_blocks: false,
        delegate_record_header_size_bytes: 12,
        print_record_header_size_bytes: 12,
      },
      exports: {
        memory: "memory",
        heap_base: "__heap_base",
        init: "onda_processor_init",
        process: "onda_process",
        events: [],
      },
      metadata: {
        latency_samples: 0,
        states: [],
        inputs: [port("in1", 2)],
        outputs: [port("out1", 1)],
        control_outputs: [],
        params: [],
        buffers: [],
        events: [],
        delegates: [],
        source_files: [],
        log_sites: [],
      },
    },
  };
}

class FakePort {
  constructor() {
    this.listeners = new Set();
    this.messages = [];
  }

  addEventListener(_type, listener) {
    this.listeners.add(listener);
  }

  removeEventListener(_type, listener) {
    this.listeners.delete(listener);
  }

  postMessage(message) {
    this.messages.push(message);
  }

  start() {}

  reply(message) {
    for (const listener of this.listeners) listener({ data: message });
  }
}

class FakeNode extends EventTarget {
  constructor(context, name, options) {
    super();
    this.context = context;
    this.name = name;
    this.options = options;
    this.port = new FakePort();
  }
}

class InitializedFakeNode extends FakeNode {
  constructor(...args) {
    super(...args);
    const postMessage = this.port.postMessage.bind(this.port);
    this.port.postMessage = (message) => {
      postMessage(message);
      if (message.type === "init") {
        queueMicrotask(() => this.port.reply({
          type: "onda-ok",
          requestId: message.requestId,
        }));
      }
    };
  }
}

class FailingInitFakeNode extends FakeNode {
  constructor(...args) {
    super(...args);
    this.disconnected = false;
    const postMessage = this.port.postMessage.bind(this.port);
    this.port.postMessage = (message) => {
      postMessage(message);
      if (message.type === "init") {
        queueMicrotask(() => this.port.reply({
          type: "onda-status",
          operation: 2,
          requestId: message.requestId,
          status: PROCESSOR_EXECUTION_RUNTIME_SAFETY_FAILURE,
          error: "initialization failed",
        }));
      }
    };
  }

  disconnect() {
    this.disconnected = true;
  }
}

function createTestOutputRing(delegateCapacity = 64, printCapacity = 64) {
  const buffer = createExecutionOutputRing(delegateCapacity, printCapacity, 1024);
  return { buffer, ring: openExecutionOutputRing(buffer) };
}

function writeTestOutput(ring, fields, delegateStorage = null, printStorage = null) {
  const delegate = delegateStorage ?? new Uint8Array(0);
  const print = printStorage ?? new Uint8Array(0);
  assert.equal(writeExecutionOutputRing(ring, {
    operation: EXECUTION_OPERATION_PROCESS,
    operationIndex: 0,
    delegateSubscriptionId: 0,
    delegateUsed: delegate.byteLength,
    delegateRecordCount: 0,
    delegateOverflowCount: 0,
    delegateTransportDropCount: 0,
    printSubscriptionId: 0,
    printUsed: print.byteLength,
    printRecordCount: 0,
    printOverflowCount: 0,
    printTransportDropCount: 0,
    ...fields,
  }, delegate, print), true);
}

function i32PrintRecord(siteIndex, value, sequence = 0) {
  const storage = new Uint8Array(16);
  const view = new DataView(storage.buffer);
  view.setUint32(0, siteIndex, true);
  view.setUint32(4, 4, true);
  view.setUint32(8, sequence, true);
  view.setInt32(12, value, true);
  return storage;
}

test("Web Audio constants match the processor ABI", () => {
  assert.equal(ONDA_INIT_PRESERVE_PINNED, PROCESSOR_INIT_PRESERVE_PINNED);
  assert.equal(ONDA_INIT_FULL, PROCESSOR_INIT_FULL);
  assert.equal(WEBAUDIO_EXECUTION_OK, PROCESSOR_EXECUTION_OK);
  assert.equal(WEBAUDIO_RUNTIME_SAFETY_FAILURE, PROCESSOR_EXECUTION_RUNTIME_SAFETY_FAILURE);
  assert.equal(WEBAUDIO_EXECUTION_INPUT_REJECTED, PROCESSOR_EXECUTION_INPUT_REJECTED);
  assert.equal(WORKLET_EXECUTION_OK, PROCESSOR_EXECUTION_OK);
  assert.equal(WORKLET_RUNTIME_SAFETY_FAILURE, PROCESSOR_EXECUTION_RUNTIME_SAFETY_FAILURE);
  assert.equal(WORKLET_EXECUTION_INPUT_REJECTED, PROCESSOR_EXECUTION_INPUT_REJECTED);
  assert.equal(WORKLET_BEGIN_BLOCK, PROCESSOR_BEGIN_BLOCK);
  assert.equal(WORKLET_END_BLOCK, PROCESSOR_END_BLOCK);
  assert.equal(WORKLET_FULL_BLOCK, PROCESSOR_FULL_BLOCK);
  assert.equal(WORKLET_INIT_PRESERVE_PINNED, PROCESSOR_INIT_PRESERVE_PINNED);
  assert.equal(WORKLET_INIT_FULL, PROCESSOR_INIT_FULL);
});

test("closed processors reject new work and settle pending requests", async () => {
  const node = new FakeNode({}, ONDA_AUDIO_WORKLET_PROCESSOR_NAME, {});
  const processor = new OndaAudioProcessor(node, artifact().metadata);
  const pending = processor.request("event", { event: "note", payload: new Uint8Array() });
  const reason = new Error("closed by host");

  processor.close(reason);
  processor.close();

  await assert.rejects(pending, reason);
  await assert.rejects(processor.trigger("note"), reason);
  assert.throws(() => processor.onExecutionError(() => {}), reason);
  assert.throws(() => processor.onPrint(() => {}), reason);
  assert.equal(node.port.messages.length, 1);
});

test("processorerror closes the adapter and rejects pending and future requests", async () => {
  const node = new FakeNode({}, ONDA_AUDIO_WORKLET_PROCESSOR_NAME, {});
  const processor = new OndaAudioProcessor(node, artifact().metadata);
  const reported = [];
  processor.onExecutionError((error) => reported.push(error));
  const pending = processor.request("init");
  node.dispatchEvent(new Event("processorerror"));
  assert.equal(processor.closed, true);
  await assert.rejects(pending, /AudioWorklet processor failed/);
  await assert.rejects(processor.request("init"), /AudioWorklet processor failed/);
  assert.equal(reported.length, 1);
  assert.equal(node.port.listeners.size, 0);
  node.dispatchEvent(new Event("processorerror"));
  assert.equal(reported.length, 1);
});

test("event triggers reject unknown payload parameters before posting work", async () => {
  const source = artifact();
  source.metadata.metadata.events = [{
    name: "note",
    schema: { params: [{ name: "gain", ty: { kind: "scalar", encoding: "f32" } }] },
  }];
  const node = new FakeNode();
  const processor = new OndaAudioProcessor(node, source.metadata);

  await assert.rejects(processor.trigger("note", { gain: 1, typo: 2 }), /unexpected payload parameter 'typo'/);
  assert.equal(node.port.messages.length, 0);

  const pending = processor.trigger("note", { gain: 1 });
  const request = node.port.messages.at(-1);
  assert.equal(request.type, "event");
  node.port.reply({ type: "onda-ok", requestId: request.requestId });
  await pending;
  processor.close();
});

test("event triggers ignore unknown nonnegative indices but reject unknown names", async () => {
  const source = artifact();
  source.metadata.metadata.events = [{ name: "note", schema: { params: [] } }];
  const node = new FakeNode();
  const processor = new OndaAudioProcessor(node, source.metadata);

  const pending = processor.trigger(99, { ignored: true });
  const request = node.port.messages.at(-1);
  assert.equal(request.type, "event");
  assert.equal(request.event, 99);
  assert.equal(request.payload.byteLength, 0);
  node.port.reply({ type: "onda-ok", requestId: request.requestId });
  await pending;
  await assert.rejects(processor.trigger(-1), /unknown Onda event '-1'/);
  await assert.rejects(processor.trigger("missing"), /unknown Onda event 'missing'/);
  assert.equal(node.port.messages.length, 1);
  processor.close();
});

test("event triggers require metadata before classifying numeric indices", async () => {
  const node = new FakeNode();
  const processor = new OndaAudioProcessor(node);

  await assert.rejects(
    processor.trigger(0, { gain: 1 }),
    /event triggers require processor metadata/,
  );
  assert.equal(node.port.messages.length, 0);
  processor.close();
});

test("execution failures preserve their generated status", async () => {
  const source = artifact();
  source.metadata.metadata.events = [{ name: "note", schema: { params: [] } }];
  const node = new FakeNode();
  const processor = new OndaAudioProcessor(node, source.metadata);
  const reported = [];
  processor.onExecutionError((error) => reported.push(error));
  const pending = processor.trigger("note");
  const request = node.port.messages.at(-1);
  node.port.reply({
    type: "onda-status",
    operation: 3,
    requestId: request.requestId,
    status: PROCESSOR_EXECUTION_INPUT_REJECTED,
    error: "event input rejected",
  });

  await assert.rejects(pending, (error) => {
    assert.ok(error instanceof OndaExecutionError);
    assert.equal(error.operation, "event");
    assert.equal(error.status, PROCESSOR_EXECUTION_INPUT_REJECTED);
    return true;
  });
  assert.deepEqual(reported, []);
  processor.close();
});

test("delivers render failures through typed execution-error listeners", () => {
  const node = new FakeNode();
  const processor = new OndaAudioProcessor(node, artifact().metadata);
  const errors = [];
  const unsubscribe = processor.onExecutionError((error) => errors.push(error));

  node.port.reply({
    type: "onda-status",
    operation: 1,
    status: PROCESSOR_EXECUTION_RUNTIME_SAFETY_FAILURE,
    error: "processor process failed",
  });

  assert.equal(errors.length, 1);
  assert.ok(errors[0] instanceof OndaExecutionError);
  assert.equal(errors[0].operation, "process");
  assert.equal(errors[0].status, PROCESSOR_EXECUTION_RUNTIME_SAFETY_FAILURE);
  assert.equal(unsubscribe(), true);
  assert.equal(unsubscribe(), false);

  node.port.reply({
    type: "onda-status",
    operation: 1,
    status: PROCESSOR_EXECUTION_RUNTIME_SAFETY_FAILURE,
    error: "processor process failed again",
  });
  assert.equal(errors.length, 1);
  processor.close();
});

test("derives explicit Web Audio channel options from processor metadata", () => {
  const options = ondaAudioWorkletNodeOptions(artifact(), {
    nodeOptions: {
      numberOfInputs: 0,
      outputChannelCount: [8],
    },
  });
  assert.equal(options.numberOfInputs, 1);
  assert.equal(options.numberOfOutputs, 1);
  assert.equal(options.channelCount, 2);
  assert.equal(options.channelInterpretation, "discrete");
  assert.deepEqual(options.outputChannelCount, [1]);
  assert.deepEqual(options.processorOptions.params, {});
  assert.equal(options.processorOptions.paramSmoothingSeconds, 0);
});

test("Web Audio configures host smoothing independently of compilation", () => {
  assert.equal(ondaAudioWorkletNodeOptions(artifact(), {
    paramSmoothingSeconds: 0.03,
  }).processorOptions.paramSmoothingSeconds, 0.03);
  for (const duration of [-1, NaN, Infinity, Number.MAX_VALUE]) {
    assert.throws(() => ondaAudioWorkletNodeOptions(artifact(), {
      paramSmoothingSeconds: duration,
    }), /paramSmoothingSeconds/);
  }
});

test("rejects unknown initial parameters before worklet construction", () => {
  assert.throws(
    () => ondaAudioWorkletNodeOptions(artifact(), { params: { gain: 1 } }),
    /unknown Onda parameter 'gain'/,
  );
  assert.throws(
    () => ondaAudioWorkletNodeOptions(artifact(), { params: [1] }),
    /unknown Onda parameter '0'/,
  );
  assert.throws(
    () => ondaAudioWorkletNodeOptions(artifact(), { onPrint: true }),
    /initial print listener must be a function/,
  );
});

test("rejects invalid processor channel metadata", () => {
  const source = artifact();
  source.metadata.metadata.outputs[0].array_len = -1;
  assert.throws(
    () => ondaAudioWorkletNodeOptions(source),
    /array_len/,
  );
});

test("registers the worklet before constructing the public processor node", async () => {
  const modules = [];
  const context = {
    sampleRate: 48_000,
    audioWorklet: {
      addModule: async (url) => modules.push(String(url)),
    },
  };
  const processor = await createOndaAudioProcessor(context, artifact(), {
    workletUrl: "/onda-worklet.js",
    AudioWorkletNode: FakeNode,
  });
  assert.equal(modules.length, 1);
  assert.equal(processor.node.name, ONDA_AUDIO_WORKLET_PROCESSOR_NAME);
  assert.equal(
    processor.node.options.processorOptions.wasmModule instanceof WebAssembly.Module,
    true,
  );
  assert.equal("wasmBytes" in processor.node.options.processorOptions, false);
  assert.equal(processor.node.options.processorOptions.initialize, false);
});

test("initialized creation awaits status-bearing full initialization", async () => {
  const context = {
    sampleRate: 48_000,
    audioWorklet: { addModule: async () => {} },
  };
  const processor = await createOndaAudioProcessorInitialized(context, artifact(), {
    AudioWorkletNode: InitializedFakeNode,
  });
  assert.equal(processor.node.options.processorOptions.initialize, false);
  assert.equal(processor.node.options.processorOptions.printCollectionEnabled, false);
  assert.equal(processor.node.port.messages.at(-1).type, "init");
  assert.equal(processor.node.port.messages.at(-1).mode, ONDA_INIT_FULL);
});

test("initialized creation rejects generated initialization failures", async () => {
  const context = {
    sampleRate: 48_000,
    audioWorklet: { addModule: async () => {} },
  };
  let node;
  class CapturedFailingInitNode extends FailingInitFakeNode {
    constructor(...args) {
      super(...args);
      node = this;
    }
  }
  await assert.rejects(
    createOndaAudioProcessorInitialized(context, artifact(), {
      AudioWorkletNode: CapturedFailingInitNode,
    }),
    (error) => {
      assert.ok(error instanceof OndaExecutionError);
      assert.equal(error.operation, "init");
      assert.equal(error.status, PROCESSOR_EXECUTION_RUNTIME_SAFETY_FAILURE);
      return true;
    },
  );
  assert.equal(node.disconnected, true);
  assert.equal(node.port.listeners.size, 0);
});

test("initialized creation rejects a worklet constructor failure", async () => {
  let node;
  class BrokenConstructorNode extends FakeNode {
    constructor(...args) {
      super(...args);
      node = this;
      // Browser processor construction fails asynchronously, without a port reply.
      setTimeout(() => this.dispatchEvent(new Event("processorerror")), 0);
    }
  }
  await assert.rejects(createOndaAudioProcessorInitialized({
    sampleRate: 48_000,
    audioWorklet: { async addModule() {} },
  }, artifact(), { AudioWorkletNode: BrokenConstructorNode }), /AudioWorklet processor failed/);
  assert.equal(node.port.listeners.size, 0);
});

test("initialized creation delivers diagnostic prints before rejecting", async () => {
  const source = artifact();
  source.metadata.metadata.log_sites = [{
    index: 0,
    label: "init",
    source: { file: null, line: 1, column: 1, end_line: 1, end_column: 10 },
    lexical_owner: "program",
    declaration: "init",
    argument_types: ["i32"],
    payload_size_bytes: 4,
  }];
  const context = {
    sampleRate: 48_000,
    audioWorklet: { addModule: async () => {} },
  };
  const batches = [];
  class FailingInitWithPrintFakeNode extends FailingInitFakeNode {
    constructor(...args) {
      super(...args);
      const postMessage = this.port.postMessage.bind(this.port);
      const processorOptions = this.options.processorOptions;
      const ring = openExecutionOutputRing(processorOptions.executionOutputRing);
      this.port.postMessage = (message) => {
        if (message.type === "init") {
          const storage = i32PrintRecord(0, 42);
          writeTestOutput(ring, {
            operation: EXECUTION_OPERATION_INIT,
            printSubscriptionId: processorOptions.printSubscriptionId,
            printUsed: storage.byteLength,
            printRecordCount: 1,
          }, null, storage);
        }
        postMessage(message);
      };
    }
  }

  await assert.rejects(
    createOndaAudioProcessorInitialized(context, source, {
      AudioWorkletNode: FailingInitWithPrintFakeNode,
      onPrint: (batch) => batches.push(batch),
    }),
    OndaExecutionError,
  );
  assert.equal(batches.length, 1);
  assert.equal(batches[0].text, "init: 42\n");
});

test("initialized creation installs its print listener before worklet output arrives", async () => {
  const source = artifact();
  source.metadata.metadata.log_sites = [{
    index: 0,
    label: "init",
    source: { file: null, line: 1, column: 1, end_line: 1, end_column: 10 },
    lexical_owner: "program",
    declaration: "init",
    argument_types: ["i32"],
    payload_size_bytes: 4,
  }];
  const context = {
    sampleRate: 48_000,
    audioWorklet: { addModule: async () => {} },
  };
  const batches = [];
  const processor = await createOndaAudioProcessorInitialized(context, source, {
    AudioWorkletNode: InitializedFakeNode,
    onPrint: (batch) => batches.push(batch),
  });
  assert.equal(processor.node.options.processorOptions.printCollectionEnabled, true);
  assert.equal(processor.node.options.processorOptions.printSubscriptionId, 1);

  const storage = i32PrintRecord(0, 42);
  writeTestOutput(processor.executionOutputRing, {
    operation: EXECUTION_OPERATION_INIT,
    printSubscriptionId: 1,
    printUsed: storage.byteLength,
    printRecordCount: 1,
  }, null, storage);
  processor.drainExecutionOutput();
  assert.equal(batches[0].text, "init: 42\n");
  processor.close();
});

test("rejects a processor compiled for a different AudioContext sample rate", async () => {
  const context = {
    sampleRate: 44_100,
    audioWorklet: { addModule: async () => {} },
  };
  await assert.rejects(
    createOndaAudioProcessor(context, artifact(), {
      AudioWorkletNode: FakeNode,
    }),
    /compiled for 48000 Hz.*runs at 44100 Hz/,
  );
});

test("rejects Web Audio processors without a render-quantum audio surface", () => {
  const source = artifact();
  source.metadata.metadata.inputs = [];
  source.metadata.metadata.outputs = [];
  assert.throws(
    () => ondaAudioWorkletNodeOptions(source),
    /at least one audio input or output/,
  );
});

test("can reuse a processor module compiled off the audio rendering thread", async () => {
  const source = artifact();
  const compiledModule = await compileOndaProcessorModule(source);
  const options = ondaAudioWorkletNodeOptions(source, {
    compiledModule,
    eventPayloadCapacityBytes: 8192,
  });

  assert.equal(options.processorOptions.wasmModule, compiledModule);
  assert.equal(options.processorOptions.eventPayloadCapacityBytes, 8192);
  assert.equal("wasmBytes" in options.processorOptions, false);
});

test("correlates control responses and preserves caller snapshot storage", async () => {
  const node = new FakeNode();
  const processor = new OndaAudioProcessor(node);
  const pending = processor.setParam("gain", 0.5);
  const request = node.port.messages.at(-1);
  node.port.reply({ type: "onda-ok", requestId: request.requestId });
  await pending;

  const snapshot = new Uint8Array([1, 2, 3]);
  const restore = processor.restoreSnapshot(snapshot);
  const restoreRequest = node.port.messages.at(-1);
  assert.notEqual(restoreRequest.snapshot.buffer, snapshot.buffer);
  assert.deepEqual([...snapshot], [1, 2, 3]);
  node.port.reply({ type: "onda-ok", requestId: restoreRequest.requestId });
  await restore;

  const init = processor.init(ONDA_INIT_PRESERVE_PINNED);
  const initRequest = node.port.messages.at(-1);
  assert.equal(initRequest.type, "init");
  assert.equal(initRequest.mode, ONDA_INIT_PRESERVE_PINNED);
  node.port.reply({ type: "onda-ok", requestId: initRequest.requestId });
  await init;

  const fullInit = processor.init(ONDA_INIT_FULL);
  const fullInitRequest = node.port.messages.at(-1);
  assert.equal(fullInitRequest.type, "init");
  assert.equal(fullInitRequest.mode, ONDA_INIT_FULL);
  node.port.reply({ type: "onda-ok", requestId: fullInitRequest.requestId });
  await fullInit;
  processor.close();
});

test("formats worklet print records on the main side", () => {
  const source = artifact();
  source.metadata.metadata.log_sites = [{
    index: 0,
    label: "value",
    source: { file: null, line: 1, column: 1, end_line: 1, end_column: 10 },
    lexical_owner: "program",
    declaration: "sample",
    argument_types: ["i32"],
    payload_size_bytes: 4,
  }];
  const node = new FakeNode();
  const output = createTestOutputRing(0, 64);
  const processor = new OndaAudioProcessor(
    node,
    source.metadata,
    undefined,
    output.buffer,
  );
  const batches = [];
  const unsubscribe = processor.onPrint((batch) => batches.push(batch));
  const subscription = node.port.messages.at(-1);
  assert.equal(subscription.type, "print-subscription");
  assert.equal(subscription.enabled, true);
  const storage = new Uint8Array(16);
  const view = new DataView(storage.buffer);
  view.setUint32(0, 0, true);
  view.setUint32(4, 4, true);
  view.setUint32(8, 0, true);
  view.setInt32(12, 42, true);
  writeTestOutput(output.ring, {
    printSubscriptionId: subscription.subscriptionId,
    printUsed: storage.byteLength,
    printRecordCount: 1,
    printOverflowCount: 2,
    printTransportDropCount: 3,
  }, null, storage);
  processor.drainExecutionOutput();
  assert.equal(batches[0].text, "value: 42\n");
  assert.equal(batches[0].entries[0].values[0].value, 42);
  assert.equal(batches[0].overflowCount, 2);
  assert.equal(batches[0].transportDropCount, 3);
  assert.equal(unsubscribe(), true);
  assert.deepEqual(node.port.messages.at(-1), {
    type: "print-subscription",
    enabled: false,
    subscriptionId: subscription.subscriptionId,
  });
  writeTestOutput(output.ring, {
    printSubscriptionId: subscription.subscriptionId,
    printUsed: storage.byteLength,
    printRecordCount: 1,
  }, null, storage);
  processor.drainExecutionOutput();
  assert.equal(batches.length, 1);
  processor.close();
});

test("subscribes lazily and decodes delegate records on the main side", () => {
  const source = artifact();
  source.metadata.metadata.delegates = [{
    name: "report",
    schema: { params: [
      { name: "code", ty: { kind: "scalar", encoding: "i32" } },
      { name: "values", ty: { kind: "slice", element: { kind: "scalar", encoding: "f32" } } },
    ] },
    params: [
      {
        name: "code",
        scalar: "i32",
        array_len: 1,
        is_array: false,
        is_slice: false,
        element_size_bytes: 4,
      },
      {
        name: "values",
        scalar: "f32",
        array_len: 0,
        is_array: false,
        is_slice: true,
        element_size_bytes: 4,
      },
    ],
  }];
  const node = new FakeNode();
  const output = createTestOutputRing(64, 0);
  const processor = new OndaAudioProcessor(
    node,
    source.metadata,
    undefined,
    output.buffer,
  );
  const batches = [];
  const unsubscribe = processor.onDelegates((batch) => batches.push(batch));
  const subscription = node.port.messages.at(-1);
  assert.equal(subscription.type, "delegate-subscription");
  assert.equal(subscription.enabled, true);

  const storage = new Uint8Array(28);
  const view = new DataView(storage.buffer);
  view.setUint32(0, 0, true);
  view.setUint32(4, 16, true);
  view.setUint32(8, 0, true);
  view.setInt32(12, 7, true);
  view.setInt32(16, 2, true);
  view.setFloat32(20, 1.25, true);
  view.setFloat32(24, -2.5, true);
  writeTestOutput(output.ring, {
    delegateSubscriptionId: subscription.subscriptionId,
    delegateUsed: storage.byteLength,
    delegateRecordCount: 1,
    delegateOverflowCount: 2,
    delegateTransportDropCount: 3,
  }, storage);
  processor.drainExecutionOutput();

  assert.deepEqual(batches, [{
    type: "onda-delegates",
    operation: "process",
    occurrences: [{
      sequence: 0,
      index: 0,
      name: "report",
      values: { code: 7, values: [1.25, -2.5] },
    }],
    overflowCount: 2,
    transportDropCount: 3,
  }]);
  assert.equal(unsubscribe(), true);
  assert.deepEqual(node.port.messages.at(-1), {
    type: "delegate-subscription",
    enabled: false,
    subscriptionId: subscription.subscriptionId,
  });
  processor.close();
});

test("delivers print and delegate callbacks in call-local source order", () => {
  const source = artifact();
  source.metadata.metadata.log_sites = [{
    index: 0,
    label: null,
    source: { file: null, line: 1, column: 1, end_line: 1, end_column: 1 },
    lexical_owner: "program",
    declaration: "sample",
    argument_types: ["i32"],
    payload_size_bytes: 4,
  }];
  source.metadata.metadata.delegates = [{
    name: "tick",
    schema: { params: [{ name: "value", ty: { kind: "scalar", encoding: "i32" } }] },
    params: [{
      name: "value",
      scalar: "i32",
      array_len: 1,
      is_array: false,
      is_slice: false,
      element_size_bytes: 4,
    }],
  }];
  const node = new FakeNode();
  const output = createTestOutputRing(64, 64);
  const processor = new OndaAudioProcessor(
    node,
    source.metadata,
    undefined,
    output.buffer,
  );
  const delivered = [];
  processor.onPrint((batch) => delivered.push(`print:${batch.entries[0].values[0].value}`));
  const printSubscription = node.port.messages.at(-1).subscriptionId;
  processor.onDelegates((batch) => delivered.push(`delegate:${batch.occurrences[0].values.value}`));
  const delegateSubscription = node.port.messages.at(-1).subscriptionId;

  const printStorage = new Uint8Array(32);
  const printView = new DataView(printStorage.buffer);
  for (const [offset, sequence, value] of [[0, 0, 11], [16, 2, 33]]) {
    printView.setUint32(offset, 0, true);
    printView.setUint32(offset + 4, 4, true);
    printView.setUint32(offset + 8, sequence, true);
    printView.setInt32(offset + 12, value, true);
  }
  const delegateStorage = new Uint8Array(16);
  const delegateView = new DataView(delegateStorage.buffer);
  delegateView.setUint32(0, 0, true);
  delegateView.setUint32(4, 4, true);
  delegateView.setUint32(8, 1, true);
  delegateView.setInt32(12, 22, true);
  writeTestOutput(output.ring, {
    printSubscriptionId: printSubscription,
    printUsed: printStorage.byteLength,
    printRecordCount: 2,
    delegateSubscriptionId: delegateSubscription,
    delegateUsed: delegateStorage.byteLength,
    delegateRecordCount: 1,
  }, delegateStorage, printStorage);
  assert.deepEqual(delivered, []);
  processor.drainExecutionOutput();
  assert.deepEqual(delivered, ["print:11", "delegate:22", "print:33"]);
  processor.close();
});

test("converts normalized parameters before posting a plain worklet write", async () => {
  const source = artifact();
  source.metadata.metadata.params = [{
    name: "cutoff",
    type_repr: "f32",
    scalar: "f32",
    array_len: 1,
    element_size_bytes: 4,
    slot_offset: 0,
    byte_offset: 0,
    state_byte_offset: null,
    byte_size: 4,
    default_reprs: ["440"],
    range_min_repr: "20",
    range_max_repr: "20000",
    param_control: {
      scale: "log",
      curve: null,
      unit: "Hz",
      step_repr: null,
      step_count: null,
    },
  }];
  const node = new FakeNode();
  const processor = new OndaAudioProcessor(node, source.metadata);

  const pending = processor.setParamElementNormalized("cutoff", 0, 0.5);
  const request = node.port.messages.at(-1);
  assert.equal(request.type, "set-param");
  assert.equal(request.param, "cutoff");
  assert.equal(request.element, 0);
  assert.ok(Math.abs(request.value - Math.sqrt(20 * 20_000)) < 1e-12);
  node.port.reply({ type: "onda-ok", requestId: request.requestId });
  await pending;
  processor.close();
});

test("constrains plain parameters before posting to the worklet", async () => {
  const source = artifact();
  source.metadata.runtime.param_size_bytes = 4;
  source.metadata.runtime.param_align_bytes = 4;
  source.metadata.metadata.params = [{
    name: "mode",
    type_repr: "i32",
    scalar: "i32",
    array_len: 1,
    element_size_bytes: 4,
    slot_offset: 0,
    byte_offset: 0,
    state_byte_offset: null,
    byte_size: 4,
    default_reprs: ["0"],
    range_min_repr: "0",
    range_max_repr: "10",
    param_control: {
      scale: "linear",
      curve: null,
      unit: null,
      step_repr: "2",
      step_count: 5,
    },
  }];
  const options = ondaAudioWorkletNodeOptions(source, {
    params: { mode: 100 },
  });
  assert.deepEqual(options.processorOptions.params, { mode: 10 });

  const node = new FakeNode();
  const processor = new OndaAudioProcessor(node, source.metadata);

  const pending = processor.setParam("mode", 3.2);
  const request = node.port.messages.at(-1);
  assert.equal(request.type, "set-param");
  assert.equal(request.value, 4);
  node.port.reply({ type: "onda-ok", requestId: request.requestId });
  await pending;
  processor.close();
});

test("array updates constrain each element through explicit and indexed writes", async () => {
  const source = artifact();
  source.metadata.runtime.param_size_bytes = 8;
  source.metadata.runtime.param_align_bytes = 4;
  source.metadata.metadata.params = [{
    name: "modes", type_repr: "i32[2]", scalar: "i32", array_len: 2,
    element_size_bytes: 4, slot_offset: 0, byte_offset: 0, state_byte_offset: null,
    byte_size: 8, default_reprs: ["0", "4"], range_min_repr: "0", range_max_repr: "10",
    param_control: { scale: "linear", curve: null, unit: null, step_repr: "2", step_count: 5 },
  }];
  const options = ondaAudioWorkletNodeOptions(source, { params: { modes: [3, 100] } });
  assert.deepEqual(options.processorOptions.params, { modes: [4, 10] });
  const node = new FakeNode();
  const processor = new OndaAudioProcessor(node, source.metadata);
  const pending = processor.setParamElementNormalized("modes", 1, 0.6);
  const request = node.port.messages.at(-1);
  assert.equal(request.param, "modes");
  assert.equal(request.element, 1);
  assert.equal(request.value, 6);
  node.port.reply({ type: "onda-ok", requestId: request.requestId });
  await pending;
  await assert.rejects(processor.setParamElement("modes", 2, 0), /out of bounds/);
  await assert.rejects(processor.setParam("modes[2]", 0), /out of bounds/);
  const elements = processor.paramElements.get(processor.paramInfo[0]);
  const control = processor.paramControls.get(elements.get(1));
  for (const update of [
    () => processor.setParamElement("modes", 1, 5),
    () => processor.setParamElementNormalized("modes", 1, 0.6),
    () => processor.setParam("modes[1]", 5),
    () => processor.setParamNormalized("modes[1]", 0.6),
    () => processor.setParam("modes", [3, 5]),
  ]) {
    const pending = update();
    const request = node.port.messages.at(-1);
    node.port.reply({ type: "onda-ok", requestId: request.requestId });
    await pending;
    assert.equal(processor.paramControls.get(elements.get(1)), control);
  }
  assert.equal(elements.size, 2);
  processor.close();
});


test("live smoothing updates are acknowledged and reject invalid durations before posting", async () => {
  const node = new FakeNode();
  const processor = new OndaAudioProcessor(node, artifact().metadata);
  for (const seconds of [-1, NaN, Infinity, Number.MAX_VALUE, "3"]) {
    await assert.rejects(processor.setParamSmoothingSeconds(seconds), /paramSmoothingSeconds/);
  }
  assert.equal(node.port.messages.length, 0);
  for (const seconds of [0.03, 0]) {
    const pending = processor.setParamSmoothingSeconds(seconds);
    const request = node.port.messages.at(-1);
    assert.equal(request.type, "set-param-smoothing");
    assert.equal(request.seconds, seconds);
    node.port.reply({ type: "onda-ok", requestId: request.requestId });
    await pending;
  }
  processor.close();
});
