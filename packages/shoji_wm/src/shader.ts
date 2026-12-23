import type {
  BackdropBlurOptions,
  BackdropSourceHandle,
  XrayBackdropSourceHandle,
  BlendMode,
  BlendStageHandle,
  CompiledEffectHandle,
  DualKawaseBlurStageHandle,
  EffectInputHandle,
  NoiseKind,
  NoiseStageHandle,
  SaveStageHandle,
  ShaderModuleHandle,
  ShaderStageHandle,
  PaintOutsets,
  PaintShaderHandle,
  ShaderInputHandle,
  UnitStageHandle,
  ImageSourceHandle,
  NamedTextureHandle,
  StateTextureHandle,
  StateTextureSourceHandle,
  EffectStateTextureFormat,
  EffectStateResizePolicy,
  RenderToStageHandle,
  EffectDependencyHandle,
  ShaderUniformArrayElement,
  ShaderUniformArrayHandle,
  ShaderUniformArrayValues,
  ShaderUniformMap,
  EffectAlphaMode,
  EffectOptimizeOptions,
  EffectInvalidationPolicyHandle,
  EffectOutsets,
  LayerEffectHandle,
  LayerEffectRegion,
  LayerEffectInputHandle,
  LayerSourceHandle,
  PopupEffectHandle,
  PopupEffectInputHandle,
  PopupSourceHandle,
  WindowEffectHandle,
  WindowSourceHandle,
  MaybeSignal,
} from "./types";

let assetBaseDir = "/";

export interface CompileEffectOptions {
  input: EffectInputHandle;
  /**
   * Logical padding around the visible content used as the pipeline working
   * area. The final pipeline result is cropped back to the content rect.
   */
  capturePadding?: MaybeSignal<number>;
  invalidate?: EffectInvalidationPolicyHandle;
  pipeline: Array<
    | ShaderStageHandle
    | NoiseStageHandle
    | DualKawaseBlurStageHandle
    | SaveStageHandle
    | BlendStageHandle
    | UnitStageHandle
    | RenderToStageHandle
  >;
  /**
   * Output alpha handling. Defaults to `"opaque"`, which forces the result
   * to full opacity to hide capture/blur alpha noise at the edges — the
   * right choice for plain backdrop blurs. Declare `"preserve"` when the
   * pipeline intentionally produces transparency (e.g. masking the blur
   * against a layer's own alpha); the pipeline is then responsible for the
   * alpha of every pixel, including the blur edge regions.
   * See {@link EffectAlphaMode}.
   */
  alpha?: EffectAlphaMode;
  /**
   * Shortcuts ShojiWM may take in this pipeline. They default to `"auto"`; writing that out
   * tells readers of the config about them. Effects inside `unit()` and `renderTo()` have their
   * own. See {@link EffectOptimizeOptions}.
   * このパイプラインで ShojiWM が行ってよい処理の省略です。省略時は `"auto"` ですが、明示して
   * おくと設定を読む人にも伝わります。`unit()` や `renderTo()` の中のエフェクトには、それぞれの
   * 指定が使われます。
   */
  optimize?: EffectOptimizeOptions;
}

export interface CompileWindowEffectOptions extends CompileEffectOptions {
  input: WindowSourceHandle;
  outsets?: EffectOutsets;
}

export interface CompileLayerEffectOptions extends CompileEffectOptions {
  input: LayerEffectInputHandle;
  outsets?: EffectOutsets;
  /** See {@link LayerEffectRegion}. / {@link LayerEffectRegion} を参照。 */
  region?: LayerEffectRegion;
}

// Base directory for relative asset paths (shaders, images, fonts). Callers
// pass the already-resolved config package root - typically the directory
// containing the nearest ancestor package.json of the entry config file.
/** @internal */
export function installAssetResolverBridge(configRoot: string): void {
  assetBaseDir = normalizePath(
    isAbsolutePath(configRoot) ? configRoot : resolvePath("/", configRoot),
  );
}

export function installShaderResolverBridge(configPath: string): void {
  assetBaseDir = dirnamePath(resolvePath(assetBaseDir, configPath));
}

export function resolveAssetPath(path: string): string {
  return isAbsolutePath(path) ? path : resolvePath(assetBaseDir, path);
}

/**
 * Load a GLSL shader from a file path (relative to the config package root).
 * Returns a handle that can be passed to `shaderStage` or `shaderInput`.
 * 設定パッケージルートからの相対パスで GLSL シェーダーをロードします。
 * `shaderStage` または `shaderInput` に渡せるハンドルを返します。
 *
 * @example
 * ```ts
 * const myShader = loadShader("shaders/frosted.glsl");
 * ```
 */
export function loadShader(path: string): ShaderModuleHandle {
  return {
    kind: "shader-module",
    path: resolveAssetPath(path),
  };
}

function createUniformArray<Element extends ShaderUniformArrayElement>(
  element: Element,
  values: ShaderUniformArrayHandle<Element>["values"],
): ShaderUniformArrayHandle<Element> {
  return { kind: "uniform-array", element, values };
}

/**
 * Create a GLSL scalar/vector uniform array. Its length is structural, while
 * the array, each element, and each vector component may be signals.
 * GLSL のスカラー・ベクトル uniform 配列を作成します。配列長は構造として扱われ、
 * 配列全体・各要素・各ベクトル成分には Signal を指定できます。
 *
 * @example
 * ```ts
 * const phase = signal(0);
 * shaderStage(loadShader("./waves.frag"), {
 *   uniforms: {
 *     weights: uniformArray.float([1, phase, 0.25]),
 *     points: uniformArray.vec2([[0, 0], [phase, 1]]),
 *   },
 * });
 * ```
 */
export const uniformArray = {
  float(
    values: ShaderUniformArrayHandle<"float">["values"],
  ): ShaderUniformArrayHandle<"float"> {
    return createUniformArray("float", values);
  },
  vec2(
    values: ShaderUniformArrayHandle<"vec2">["values"],
  ): ShaderUniformArrayHandle<"vec2"> {
    return createUniformArray("vec2", values);
  },
  vec3(
    values: ShaderUniformArrayHandle<"vec3">["values"],
  ): ShaderUniformArrayHandle<"vec3"> {
    return createUniformArray("vec3", values);
  },
  vec4(
    values: ShaderUniformArrayHandle<"vec4">["values"],
  ): ShaderUniformArrayHandle<"vec4"> {
    return createUniformArray("vec4", values);
  },
} satisfies {
  [Element in ShaderUniformArrayElement]: (
    values: MaybeSignal<ShaderUniformArrayValues<Element>>,
  ) => ShaderUniformArrayHandle<Element>;
};

/**
 * Capture the composited scene **beneath** the current surface as an effect
 * input. This is what you use to implement blur or tint that reads the
 * wallpaper + windows behind the current window/layer.
 * 現在のサーフェスの**下**の合成済みシーンをエフェクト入力としてキャプチャします。
 * 現在のウィンドウ・レイヤーの背後にある壁紙やウィンドウを読み取るブラーや
 * 色付けを実装するときに使います。
 *
 * @example
 * ```ts
 * compileEffect({
 *   input: backdropSource(),
 *   pipeline: [dualKawaseBlur({ passes: 3 })],
 * });
 * ```
 */
export function backdropSource(): BackdropSourceHandle {
  return { kind: "backdrop-source" };
}

/**
 * Like `backdropSource`, but samples the scene as if the current surface were
 * not present (X-ray through itself). Useful for overlay-style effects that
 * need the unobstructed background.
 * `backdropSource` と同様ですが、現在のサーフェスが存在しないかのようにシーンを
 * サンプリングします（自分自身を透過）。自身に遮られていない背景が必要な
 * オーバーレイスタイルのエフェクトに便利です。
 */
export function xrayBackdropSource(): XrayBackdropSourceHandle {
  return { kind: "xray-backdrop-source" };
}

/**
 * Capture the **window's own rendered content** as an effect input.
 * Use `include: "root-surface"` to exclude sub-surfaces (popups, etc.).
 * **ウィンドウ自身のレンダリング済みコンテンツ**をエフェクト入力としてキャプチャします。
 * `include: "root-surface"` でサブサーフェス（ポップアップ等）を除外できます。
 *
 * @example
 * ```ts
 * compileWindowEffect({
 *   input: windowSource(),
 *   pipeline: [shaderStage("shaders/outline.glsl")],
 * });
 * ```
 */
export function windowSource(
  options: { include?: "full" | "root-surface" } = {},
): WindowSourceHandle {
  return {
    kind: "window-source",
    include: options.include ?? "full",
  };
}

/**
 * Capture a **layer-shell surface's own rendered content** as an effect input.
 * **レイヤーシェルサーフェス自身のレンダリング済みコンテンツ**をエフェクト入力として
 * キャプチャします。
 */
export function layerSource(
  options: { include?: "full" | "root-surface" } = {},
): LayerSourceHandle {
  return {
    kind: "layer-source",
    include: options.include ?? "full",
  };
}

/**
 * Capture a **popup's own rendered content** as an effect input. Covers both
 * window-attached and layer-attached popups.
 * **ポップアップ自身のレンダリング済みコンテンツ**をエフェクト入力としてキャプチャします。
 * ウィンドウ・レイヤー両方に付いたポップアップが対象です。
 */
export function popupSource(
  options: { include?: "full" | "root-surface" } = {},
): PopupSourceHandle {
  return {
    kind: "popup-source",
    include: options.include ?? "full",
  };
}

/**
 * Load an image from a file path (relative to the config package root) as an
 * effect input texture. Useful for custom overlays or masks.
 * 設定パッケージルートからの相対パスで画像ファイルをエフェクト入力テクスチャとして
 * ロードします。カスタムオーバーレイやマスクに便利です。
 *
 * @example
 * ```ts
 * const mask = imageSource("assets/mask.png");
 * ```
 */
export function imageSource(path: string): ImageSourceHandle {
  return {
    kind: "image-source",
    path: resolveAssetPath(path),
  };
}

/**
 * Reference a named texture previously stored by a `save()` stage in the
 * same pipeline. Use this to reuse an intermediate result in a later stage.
 * 同じパイプライン内の `save()` ステージが保存した名前付きテクスチャを参照します。
 * 中間結果を後のステージで再利用するために使います。
 *
 * @example
 * ```ts
 * pipeline: [
 *   dualKawaseBlur({ passes: 2 }),
 *   save("blurred"),
 *   shaderStage("shaders/tint.glsl", { textures: { blurred: get("blurred") } }),
 * ]
 * ```
 */
export function get(name: string): NamedTextureHandle {
  return {
    kind: "named-texture",
    name,
  };
}

/**
 * Declare a persistent texture owned independently by every effect instance.
 * The returned handle is a descriptor; GPU storage is allocated lazily.
 */
export function stateTexture(
  name: string,
  options: {
    scale?: number;
    format?: EffectStateTextureFormat;
    resize?: EffectStateResizePolicy;
  } = {},
): StateTextureHandle {
  return {
    kind: "state-texture",
    name,
    scale: options.scale ?? 1,
    format: options.format ?? "rgba8",
    resize: options.resize ?? "clear",
  };
}

/**
 * Read the latest value of persistent state. Before the first `renderTo()` in
 * a frame this is the previous frame's value; afterwards it is the newest
 * value written during the current frame.
 */
export function stateSource(
  state: StateTextureHandle,
): StateTextureSourceHandle {
  return {
    kind: "state-source",
    state,
  };
}

/**
 * Create a GLSL shader **pipeline stage** that reads the previous stage's output
 * (or the effect input) and writes to the next stage.
 * Accepts a path string or a pre-loaded `ShaderModuleHandle`.
 * 前のステージ（またはエフェクト入力）を読み取り、次のステージへ書き込む
 * GLSL シェーダー**パイプラインステージ**を作成します。
 * パス文字列または事前ロード済みの `ShaderModuleHandle` を渡せます。
 *
 * @example
 * ```ts
 * shaderStage("shaders/vignette.glsl", {
 *   uniforms: { strength: 0.4 },
 * })
 * ```
 */
export function shaderStage(
  shader: string | ShaderModuleHandle,
  options: {
    uniforms?: ShaderUniformMap;
    textures?: Record<string, EffectInputHandle>;
  } = {},
): ShaderStageHandle {
  return {
    kind: "shader-stage",
    shader: typeof shader === "string" ? loadShader(shader) : shader,
    uniforms: options.uniforms,
    textures: options.textures,
  };
}

/**
 * Create a paint shader for a component's `paint` or `overlay` prop. The GLSL
 * file defines `vec4 paint_main(PaintContext ctx)` and returns a
 * premultiplied color. ShojiWM resolves the layout to whole physical pixels
 * (`ctx.size_phy_px`, `ctx.border_phy_px`, `ctx.radius_phy_px`, ...), so the
 * shader never deals with fractional scaling. Uniform values may be signals;
 * changing one repaints without a relayout.
 * コンポーネントの `paint` / `overlay` に渡すペイントシェーダーを作成します。
 * GLSL には `vec4 paint_main(PaintContext ctx)` を定義し、乗算済みアルファの色を
 * 返します。レイアウトは整数の物理ピクセルに解決済みで渡されるため、
 * fractional scale を意識する必要はありません。
 *
 * @example
 * ```tsx
 * const glow = paintShader("./shaders/glow.frag", {
 *   uniforms: { strength: hoverAmount },
 *   outsets: 12,
 * });
 * <Box paint={glow} style={{ borderRadius: 8, background: "#202020" }} />
 * ```
 */
export function paintShader(
  shader: string | ShaderModuleHandle,
  options: {
    uniforms?: ShaderUniformMap;
    outsets?: PaintOutsets;
  } = {},
): PaintShaderHandle {
  return {
    kind: "paint-shader",
    shader: typeof shader === "string" ? loadShader(shader) : shader,
    uniforms: options.uniforms,
    outsets: options.outsets,
  };
}

/**
 * Like `shaderStage`, but used as the **input** slot of `compileEffect` rather
 * than in the pipeline array. The shader pre-processes the source texture before
 * the pipeline stages run.
 * `shaderStage` と同様ですが、パイプライン配列ではなく `compileEffect` の
 * **input** スロットに使います。パイプラインステージが実行される前に
 * ソーステクスチャを前処理します。
 */
export function shaderInput(
  shader: string | ShaderModuleHandle,
  options: {
    uniforms?: ShaderUniformMap;
    textures?: Record<string, EffectInputHandle>;
  } = {},
): ShaderInputHandle {
  return {
    kind: "shader-input",
    shader: typeof shader === "string" ? loadShader(shader) : shader,
    uniforms: options.uniforms,
    textures: options.textures,
  };
}

/**
 * Add a GPU noise overlay to the pipeline. Useful for adding film grain or
 * dithering to reduce banding on gradients/blurs.
 * パイプラインに GPU ノイズオーバーレイを追加します。フィルムグレインの追加や
 * グラデーション・ブラーのバンディング軽減のためのディザリングに便利です。
 *
 * @example
 * ```ts
 * pipeline: [dualKawaseBlur({ passes: 3 }), noise({ amount: 0.04 })]
 * ```
 */
export function noise(
  options: { kind?: NoiseKind; amount?: number } = {},
): NoiseStageHandle {
  return {
    kind: "noise",
    noiseKind: options.kind ?? "salt",
    amount: options.amount,
  };
}

/**
 * GPU dual-Kawase blur stage. Runs a downscale/upscale blur pyramid; increasing
 * `passes` spreads the blur radius, while `radius` increases each pass's
 * sampling offset. A good starting point is `{ passes: 3, radius: 4 }`.
 * GPU デュアル川瀬ブラーステージ。ダウンスケール・アップスケールのブラーピラミッドを
 * 実行します。`passes` を増やすとブラー範囲が広がり、`radius` を増やすと各パスの
 * サンプリング間隔が広がります。出発点として `{ passes: 3, radius: 4 }` が適切です。
 *
 * `scale: 0.5` processes the blur at half resolution: nearly the same look for
 * much less GPU time, which matters for large or often moving surfaces.
 * `scale: 0.5` はブラーを半分の解像度で処理します。見た目をほぼ保ったまま GPU 時間を
 * 大きく減らせるため、大きな面やよく動く面に有効です。
 *
 * @example
 * ```ts
 * pipeline: [dualKawaseBlur({ passes: 4, radius: 3 })]
 * ```
 */
export function dualKawaseBlur(
  options: BackdropBlurOptions = {},
): DualKawaseBlurStageHandle {
  return {
    kind: "dual-kawase-blur",
    radius: options.radius,
    passes: options.passes,
    scale: options.scale,
  };
}

/**
 * Save the current pipeline output to a named slot for later retrieval with
 * `get(name)`. The pipeline continues from the saved value.
 * 現在のパイプライン出力を名前付きスロットに保存し、後で `get(name)` で取得できます。
 * パイプラインは保存した値から続きます。
 *
 * @example
 * ```ts
 * pipeline: [dualKawaseBlur({ passes: 2 }), save("blurred")]
 * ```
 */
export function save(name: string): SaveStageHandle {
  return {
    kind: "save",
    name,
  };
}

/**
 * Blend another `EffectInputHandle` over the current pipeline output using the
 * given blend mode and optional alpha.
 * 指定したブレンドモードとオプションのアルファを使って、別の `EffectInputHandle` を
 * 現在のパイプライン出力にブレンドします。
 *
 * @example Tint a blurred backdrop with semi-transparent color
 * ```ts
 * pipeline: [
 *   dualKawaseBlur({ passes: 3 }),
 *   blend(imageSource("assets/overlay.png"), { mode: "screen", alpha: 0.5 }),
 * ]
 * ```
 */
export function blend(
  input: EffectInputHandle,
  options: { mode?: BlendMode; alpha?: number } = {},
): BlendStageHandle {
  return {
    kind: "blend",
    input,
    mode: options.mode,
    alpha: options.alpha,
  };
}

/**
 * Wrap a compiled `CompiledEffectHandle` as a pipeline stage so it can be
 * embedded inside another effect's pipeline as a reusable sub-effect.
 * コンパイル済みの `CompiledEffectHandle` をパイプラインステージとしてラップし、
 * 別のエフェクトのパイプライン内に再利用可能なサブエフェクトとして組み込みます。
 */
export function unit(effect: CompiledEffectHandle): UnitStageHandle {
  return {
    kind: "unit",
    effect,
  };
}

/**
 * Run a side pipeline into persistent state while leaving the outer
 * pipeline's current texture unchanged.
 */
export function renderTo(
  target: StateTextureHandle,
  options: Omit<CompileEffectOptions, "invalidate">,
): RenderToStageHandle {
  return {
    kind: "render-to",
    target,
    effect: compileEffect({
      ...options,
      invalidate: { kind: "always" },
    }),
  };
}

/**
 * Like `renderTo()`, but the side pipeline only re-runs when one of the sources
 * listed in `dependsOn` changed since the state was last written. On every
 * other run it is skipped entirely and the state keeps its previous contents.
 *
 * Use it for expensive work that depends only on the subject itself — a
 * distance field or mask derived from a layer's silhouette, say — inside an
 * effect whose outer pipeline has to re-run whenever the backdrop changes.
 *
 * `renderTo()` と同じですが、`dependsOn` に挙げたソースが前回の書き込みから
 * 変化したときだけサイドパイプラインを再実行します。それ以外の実行では丸ごと
 * スキップされ、state は前回の内容を保持します。レイヤーのシルエットから作る
 * 距離場やマスクのように「対象そのものにしか依存しない重い処理」を、背景が
 * 変わるたびに再実行される外側パイプラインの中へ置くためのものです。
 *
 * Rules / ルール:
 * - **Declare every source the side pipeline really reads.** The compositor
 *   cannot see inside GLSL, so an undeclared dependency leaves a stale result.
 *   `SHOJI_RENDER_TO_IF_DIRTY_ALWAYS=1` makes it behave like `renderTo()` to
 *   check for that.
 *   サイドパイプラインが実際に読むソースはすべて宣言してください。宣言漏れは
 *   古い結果が残る原因になります（上記の環境変数で切り分けできます）。
 * - **Read the result with `stateSource(target)`.** Names `save()`d inside the
 *   side pipeline do not exist on skipped runs, so `get()`ting them from
 *   outside is a compile error.
 *   結果は `stateSource(target)` で読みます。サイドパイプライン内で `save()`
 *   した名前はスキップ時に存在しないため、外から `get()` するとコンパイル
 *   エラーになります。
 * - The state holds the side pipeline's final texture as-is (no copy), in the
 *   same coordinate system `save()` / `get()` expose inside it.
 * - It also re-runs on its own when the state is reallocated (first use,
 *   resize, format change) or when the side pipeline's uniforms change.
 *
 * @example
 * ```ts
 * const field = stateTexture("silhouette-field", { format: "rgba16f" });
 * compileLayerEffect({
 *   input: backdropSource(),
 *   pipeline: [
 *     dualKawaseBlur({ radius: 2, passes: 2 }),
 *     renderToIfDirty(field, {
 *       dependsOn: [layerSource()],
 *       input: layerSource(),
 *       pipeline: [shaderStage(loadShader("./field.frag"))],
 *     }),
 *     shaderStage(loadShader("./glass.frag"), {
 *       textures: { field: stateSource(field) },
 *     }),
 *   ],
 * });
 * ```
 */
export function renderToIfDirty(
  target: StateTextureHandle,
  options: Omit<CompileEffectOptions, "invalidate"> & {
    dependsOn: EffectDependencyHandle[];
  },
): RenderToStageHandle {
  const { dependsOn, ...effectOptions } = options;
  if (!Array.isArray(dependsOn) || dependsOn.length === 0) {
    throw new Error(
      "renderToIfDirty(): dependsOn must list at least one of windowSource(), layerSource(), popupSource()",
    );
  }
  for (const dependency of dependsOn) {
    const kind = (dependency as { kind?: string } | undefined)?.kind;
    if (
      kind !== "window-source" &&
      kind !== "layer-source" &&
      kind !== "popup-source"
    ) {
      throw new Error(
        `renderToIfDirty(): unsupported dependency ${JSON.stringify(kind)}; use windowSource(), layerSource() or popupSource()`,
      );
    }
  }
  return {
    kind: "render-to",
    target,
    effect: compileEffect({
      ...effectOptions,
      invalidate: { kind: "always" },
    }),
    dependsOn,
  };
}

function isAbsolutePath(path: string): boolean {
  return path.startsWith("/");
}

function dirnamePath(path: string): string {
  const normalized = normalizePath(path);
  if (normalized === "/") {
    return "/";
  }
  const index = normalized.lastIndexOf("/");
  return index <= 0 ? "/" : normalized.slice(0, index);
}

function resolvePath(...paths: string[]): string {
  return normalizePath(paths.filter(Boolean).join("/"));
}

function normalizePath(path: string): string {
  const absolute = path.startsWith("/");
  const parts = path
    .split("/")
    .filter((part) => part.length > 0 && part !== ".");
  const stack: string[] = [];

  for (const part of parts) {
    if (part === "..") {
      if (stack.length > 0) {
        stack.pop();
      }
      continue;
    }
    stack.push(part);
  }

  const joined = stack.join("/");
  if (absolute) {
    return joined ? `/${joined}` : "/";
  }
  return joined || ".";
}

/**
 * Compile a background effect from a source input and a pipeline of stages.
 * The result is assigned to `COMPOSITOR.effect.background_effect` or passed
 * to `unit()` to compose it inside another effect.
 * ソース入力とステージのパイプラインから背景エフェクトをコンパイルします。
 * 結果は `COMPOSITOR.effect.background_effect` に割り当てるか、`unit()` で
 * 別のエフェクト内に組み込みます。
 *
 * @example Frosted-glass backdrop blur / すりガラス背景ブラー
 * ```ts
 * COMPOSITOR.effect.background_effect = compileEffect({
 *   input: backdropSource(),
 *   capturePadding: 32,
 *   pipeline: [dualKawaseBlur({ passes: 3, radius: 4 }), noise({ amount: 0.03 })],
 * });
 * ```
 */
export function compileEffect(
  options: CompileEffectOptions,
): CompiledEffectHandle {
  return {
    kind: "compiled-effect",
    input: options.input,
    capturePadding: options.capturePadding ?? 0,
    invalidate: options.invalidate ?? {
      kind: "on-source-damage-box",
      damagePadding: 0,
    },
    pipeline: options.pipeline,
    alpha: options.alpha ?? "opaque",
    optimize: options.optimize,
  };
}

/**
 * Compile a per-window effect. Like `compileEffect` but scoped to a single
 * window's surface. Optionally specify `outsets` to render beyond the window
 * bounds (e.g. for a drop-shadow or glow).
 * ウィンドウごとのエフェクトをコンパイルします。`compileEffect` と同様ですが、
 * 1 つのウィンドウのサーフェスにスコープされます。`outsets` でウィンドウ境界の外側に
 * レンダリングできます（ドロップシャドウやグローなど）。
 *
 * @example Per-window drop shadow / ウィンドウごとのドロップシャドウ
 * ```ts
 * // The handle goes in an assignment slot: behind | behindRootSurface | inFront | replace | replaceSubsurfaces | behindSubsurfaces.
 * COMPOSITOR.effect.window = () => ({
 *   behind: compileWindowEffect({
 *     input: windowSource(),
 *     pipeline: [shaderStage("shaders/shadow.glsl")],
 *     outsets: { top: 0, right: 20, bottom: 20, left: 20 },
 *   }),
 * });
 * ```
 */
export function compileWindowEffect(
  options: CompileWindowEffectOptions,
): WindowEffectHandle {
  return {
    kind: "window-effect",
    effect: compileEffect(options),
    outsets: options.outsets,
  };
}

/**
 * Compile a per-layer-shell-surface effect. Returned from
 * `COMPOSITOR.effect.layer` to apply an effect to a specific layer surface.
 * レイヤーシェルサーフェスごとのエフェクトをコンパイルします。
 * `COMPOSITOR.effect.layer` から返すことで特定のレイヤーサーフェスにエフェクトを適用します。
 *
 * @example Bar blur / バーブラー
 * ```ts
 * const barBlur = compileLayerEffect({
 *   input: backdropSource(),
 *   pipeline: [dualKawaseBlur({ passes: 2 })],
 * });
 * COMPOSITOR.effect.layer = (layer) =>
 *   layer.namespace.value === "bar" ? { behind: barBlur } : {};
 * ```
 *
 * @example Blur only where a large shell surface draws / 大きなシェルサーフェスの描画部分だけをブラー
 * ```ts
 * // The surface is fixed-size, but its input mask follows the visible shapes.
 * // サーフェスは固定サイズだが、入力マスクは見えている形に追従する。
 * const islandBlur = compileLayerEffect({
 *   input: backdropSource(),
 *   region: "input",
 *   outsets: 16,
 *   pipeline: [dualKawaseBlur({ passes: 2 })],
 * });
 * ```
 */
export function compileLayerEffect(
  options: CompileLayerEffectOptions,
): LayerEffectHandle {
  return {
    kind: "layer-effect",
    effect: compileEffect(options),
    outsets: options.outsets,
    region: options.region,
  };
}

export interface CompilePopupEffectOptions extends CompileEffectOptions {
  input: PopupEffectInputHandle;
  outsets?: EffectOutsets;
}

/**
 * Compile a per-popup effect. Returned from `COMPOSITOR.effect.popup` to
 * apply an effect to a specific popup (tooltip, context menu, etc.).
 * ポップアップごとのエフェクトをコンパイルします。
 * `COMPOSITOR.effect.popup` から返すことで特定のポップアップ（ツールチップ・
 * コンテキストメニュー等）にエフェクトを適用します。
 */
export function compilePopupEffect(
  options: CompilePopupEffectOptions,
): PopupEffectHandle {
  return {
    kind: "popup-effect",
    effect: compileEffect(options),
    outsets: options.outsets,
  };
}
