// Tables for latex.js. What isn't here is left as the author wrote it.

const table = (pairs) => new Map(pairs.trim().split(/\s+/).map((pair) => pair.split(":")));

/** Combining characters, so that letter + accent gives one accented letter. */
export const ACCENTS = new Map([
  ["'", "\u0301"], ["`", "\u0300"], ["^", "\u0302"], ['"', "\u0308"], ["~", "\u0303"], ["=", "\u0304"], [".", "\u0307"],
  ["u", "\u0306"], ["v", "\u030c"], ["H", "\u030b"], ["c", "\u0327"], ["k", "\u0328"], ["r", "\u030a"], ["d", "\u0323"], ["b", "\u0331"],
]);

export const LETTERS = table(`
  ss:ß o:ø O:Ø l:ł L:Ł aa:å AA:Å ae:æ AE:Æ oe:œ OE:Œ i:ı j:ȷ`);

/** Author shorthand and arXiv's own spelling of the degree sign. Only outside formulas. */
export const SHORTHAND = new Map([["deg", "°"], ["ie", "i.e."], ["eg", "e.g."], ["etal", "et al."]]);

/** Marks over a single letter in a formula. */
export const MARKS = new Map([
  ["tilde", "\u0303"], ["widetilde", "\u0303"], ["hat", "\u0302"], ["widehat", "\u0302"], ["bar", "\u0304"],
  ["overline", "\u0305"], ["vec", "\u20d7"], ["dot", "\u0307"], ["ddot", "\u0308"], ["check", "\u030c"],
]);

/** Commands that style their argument. */
export const STYLES = new Set(`emph textit textbf texttt textsc textsf textrm textup textsl textnormal textmd underline
  text mbox hbox mathrm mathbf mathit mathsf mathtt mathcal mathfrak mathscr mathnormal boldsymbol bm pmb`.split(/\s+/));

/** Commands that style what follows, or only change its size or spacing. */
export const SWITCHES = new Set(`it bf em tt sc rm sf sl cal bfseries itshape scshape ttfamily small footnotesize large
  displaystyle textstyle limits nolimits left right big Big bigg Bigg bigl bigr Bigl Bigr biggl biggr big middle`.split(/\s+/));

export const SYMBOLS = table(`
  alpha:α beta:β gamma:γ delta:δ epsilon:ε varepsilon:ε eps:ε zeta:ζ eta:η theta:θ vartheta:ϑ iota:ι kappa:κ lambda:λ mu:μ
  nu:ν xi:ξ pi:π varpi:ϖ rho:ρ varrho:ϱ sigma:σ varsigma:ς tau:τ upsilon:υ phi:φ varphi:φ chi:χ psi:ψ omega:ω
  Gamma:Γ Delta:Δ Theta:Θ Lambda:Λ Xi:Ξ Pi:Π Sigma:Σ Upsilon:Υ Phi:Φ Psi:Ψ Omega:Ω
  ell:ℓ hbar:ℏ infty:∞ partial:∂ nabla:∇ sum:∑ prod:∏ int:∫ emptyset:∅ varnothing:∅ forall:∀ exists:∃ neg:¬ lnot:¬
  prime:′ star:⋆ ast:* dagger:† circ:∘ bullet:• square:□ Box:□ diamond:⋄ top:⊤ bot:⊥ aleph:ℵ Re:ℜ Im:ℑ
  ldots:… dots:… cdots:⋯ dotsc:… dotsb:⋯ vdots:⋮
  lceil:⌈ rceil:⌉ lfloor:⌊ rfloor:⌋ langle:⟨ rangle:⟩ lvert:| rvert:| vert:| lVert:‖ rVert:‖ Vert:‖ lbrace:{ rbrace:}
  bigcup:⋃ bigcap:⋂ bigoplus:⨁ bigotimes:⨂ backslash:\\ textbackslash:\\ LaTeX:LaTeX TeX:TeX S:§ copyright:© degree:°`);

/** Written close to their operands unless the author put spaces there. */
export const OPERATORS = table(`
  times:× cdot:· pm:± mp:∓ div:÷ cup:∪ cap:∩ setminus:∖ oplus:⊕ ominus:⊖ otimes:⊗ odot:⊙ wedge:∧ land:∧ vee:∨ lor:∨
  uplus:⊎ sqcup:⊔ sqcap:⊓ rtimes:⋊ ltimes:⋉ colon:: parallel:∥`);

/** Always written with a space on both sides. */
export const RELATIONS = table(`
  in:∈ notin:∉ ni:∋ subset:⊂ supset:⊃ subseteq:⊆ supseteq:⊇ subsetneq:⊊ supsetneq:⊋ leq:≤ le:≤ leqslant:≤ geq:≥ ge:≥
  geqslant:≥ neq:≠ ne:≠ ll:≪ gg:≫ lesssim:≲ gtrsim:≳ approx:≈ sim:∼ simeq:≃ cong:≅ equiv:≡ asymp:≍ propto:∝ prec:≺
  succ:≻ preceq:⪯ succeq:⪰ perp:⊥ mid:∣ models:⊨ vdash:⊢ to:→ rightarrow:→ longrightarrow:→ leftarrow:← gets:←
  leftrightarrow:↔ Rightarrow:⇒ Longrightarrow:⇒ Leftarrow:⇐ Leftrightarrow:⇔ iff:⇔ implies:⇒ mapsto:↦ hookrightarrow:↪
  uparrow:↑ downarrow:↓ triangleq:≜`);

/** Written as words, set apart from the letters around them. */
export const WORDS = new Set(`log ln lg exp min max sup inf lim limsup liminf det dim gcd deg ker arg argmin argmax Pr sin cos
  tan cot sinh cosh tanh arcsin arccos arctan sec csc mod poly polylog`.split(/\s+/));

export const SPACES = new Map([
  [" ", " "], [",", " "], [";", " "], [":", " "], [">", " "], ["!", ""], ["/", ""], ["\\", " "], ["-", ""], ["\n", " "],
  ["quad", " "], ["qquad", " "], ["thinspace", " "], ["noindent", ""], ["par", " "], ["newline", " "],
]);

const script = (from, to) => new Map([...from].map((c, i) => [c, [...to][i]]));

export const SUPERSCRIPTS = script("0123456789+-=abcdefghijklmnoprstuvwxyzT", "⁰¹²³⁴⁵⁶⁷⁸⁹⁺⁻⁼ᵃᵇᶜᵈᵉᶠᵍʰⁱʲᵏˡᵐⁿᵒᵖʳˢᵗᵘᵛʷˣʸᶻᵀ");
export const SUBSCRIPTS = script("0123456789+-=aehijklmnoprstuvx", "₀₁₂₃₄₅₆₇₈₉₊₋₌ₐₑₕᵢⱼₖₗₘₙₒₚᵣₛₜᵤᵥₓ");

/** Double-struck capitals. Seven of them are older than the rest and live elsewhere. */
export function blackboard(letter) {
  const early = { C: "ℂ", H: "ℍ", N: "ℕ", P: "ℙ", Q: "ℚ", R: "ℝ", Z: "ℤ" };
  if (early[letter]) return early[letter];
  return /^[A-Z]$/.test(letter) ? String.fromCodePoint(0x1d538 + letter.charCodeAt(0) - 65) : null;
}
