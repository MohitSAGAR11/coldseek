import assert from "node:assert/strict";
import { test } from "node:test";

import { readable } from "../js/latex.js";

/** Each pair is [source, what a reader should see]. Most sources are real titles. */
function check(pairs) {
  for (const [source, expected] of pairs) assert.equal(readable(source), expected);
}
const same = (...texts) => check(texts.map((t) => [t, t]));
const { raw } = String;

test("accents become letters", () => {
  check([
    [raw`The nonlinear Schr\"odinger equation`, "The nonlinear Schrödinger equation"],
    [raw`Erd\"os-R\'enyi graphs, Gr\"{o}bner bases, Schr{\"o}dinger`, "Erdös-Rényi graphs, Gröbner bases, Schrödinger"],
    [raw`Programa\c{c}\~ao no Ensino M\'edio`, "Programação no Ensino Médio"],
    [raw`rje\v{s}avanju na mre\v zi`, "rješavanju na mreži"],
    [raw`bases de donn{\'e}es, d\'ependances \`a l'aide`, "bases de données, dépendances à l'aide"],
    [raw`M\=aori, Erd\H{o}s, na\"{\i}ve, Mart\'\i{}n`, "Māori, Erdős, naïve, Martín"],
    [raw`{\L}o\'s-Tarski, Stra\ss e, S{\o}ren, \O re, \AA rhus`, "Łoś-Tarski, Straße, Søren, Øre, Århus"],
  ]);
});

test("an escaped apostrophe or quote is not an accent", () => {
  check([
    [raw`Identifying Player\'s Strategies`, "Identifying Player's Strategies"],
    [raw`the word \"example\" here`, 'the word "example" here'],
  ]);
});

test("formatting commands leave only their text", () => {
  check([
    [raw`an \it{ ab initio} investigation`, "an ab initio investigation"],
    [raw`an {\it ab initio} and {\em another} one`, "an ab initio and another one"],
    [raw`all \emph{massive} and \textbf{gap\emph{less}} phases`, "all massive and gapless phases"],
    [raw`code at \url{https://example.com/a_b} or \href{https://example.com}{here}`, "code at https://example.com/a_b or here"],
    [raw`{\bf Bold} \textcolor{red}{red} \texttt{f\_x}`, "Bold red f_x"],
  ]);
});

test("escaped characters, quotes and dashes", () => {
  check([
    [raw`up to 5\% of R\&D for \$3 \#1`, "up to 5% of R&D for $3 #1"],
    ["the ``quoted'' word -- here---there, pages 1--2", "the “quoted” word – here—there, pages 1–2"],
    [raw`Fig.~1 and Smith~et~al.\ say so`, "Fig. 1 and Smith et al. say so"],
  ]);
  same("about ~100 papers", "run it with --verbose", "it's 5 o'clock");
});

test("simple formulas become plain characters", () => {
  check([
    [raw`$\epsilon$-greedy and $k$-means`, "ε-greedy and k-means"],
    [raw`Optimization of $\ell_0$-norm Adversarial Examples`, "Optimization of ℓ₀-norm Adversarial Examples"],
    [raw`Coloring with $O(\log\log n)$ colors in $O(n\log n)$`, "Coloring with O(log log n) colors in O(n log n)"],
    [raw`Edits in $\tilde{O}(n+k^3\cdot n/m)$ Time`, "Edits in Õ(n+k³·n/m) Time"],
    [raw`integration over $\mathbb{R}^s$ and $\mathbb R$`, "integration over ℝˢ and ℝ"],
    [raw`$\mathcal{O}(1)$ Rounds, $\mathrm{O}(2)$, $\mathbb{F}_2$-Linear`, "O(1) Rounds, O(2), 𝔽₂-Linear"],
    [raw`for $p\in(1,2)$ and $n \geq 3$ or $x\leq y$`, "for p ∈ (1,2) and n ≥ 3 or x ≤ y"],
    [raw`$\mathrm{P} \subsetneq \mathrm{NP}$`, "P ⊊ NP"],
    [raw`Uniform $L^\infty$-bounds, UG$^2$+, I$_\text{C}$`, "Uniform L^∞-bounds, UG²+, I_C"],
    ["VCN${}_k$-dimension", "VCNₖ-dimension"],
    [raw`$n^{1/3}$, $x_{ij}$, $x_{i+1}$, $\ell_p$, $2^{-n}$, $\mathbb{R}^{n\times m}$, $x_{\max}$`, "n^(1/3), xᵢⱼ, xᵢ₊₁, ℓₚ, 2⁻ⁿ, ℝ^(n×m), x_max"],
    [raw`$\frac{1}{2}$, $\frac{n+1}{2}$, $2\frac12$, $\sqrt{n}$, $\sqrt{n+1}$`, "1/2, (n+1)/2, 2 1/2, √n, √(n+1)"],
    [raw`$\left(1+\frac{1}{k}\right)$-approximation, $1-\delta$, $3 \times 3$, $3\times3$`, "(1+1/k)-approximation, 1-δ, 3 × 3, 3×3"],
    [raw`\(\alpha\) and $$\beta_1$$ and $\{0,1\}$, $f'(x)$, $45^\circ$`, "α and β₁ and {0,1}, f′(x), 45°"],
    [raw`The \mu-Calculus`, "The μ-Calculus"],
  ]);
});

test("shorthand that is common in abstracts", () => {
  check([
    [raw`360{\deg} Video at 20\deg C, $\deg(v)$`, "360° Video at 20° C, deg(v)"],
    [raw`In \cite{joux}, and~\citep{a2020,b2021}`, "In [joux], and [a2020,b2021]"],
    [raw`models\footnote{Code at \url{https://example.com}.} work`, "models (Code at https://example.com.) work"],
    [raw`\eg, \ie\ and \etal, or \i.e. this`, "e.g., i.e. and et al., or i.e. this"],
    [raw`$\binom{n}{2}$ and $O(n^{2-\eps})$`, "(n choose 2) and O(n^(2-ε))"],
  ]);
});

test("a formula with anything unknown stays as it is", () => {
  same(
    raw`over $\F_{2^{2m}}$ and $\sqrt[3]{n}$`,
    raw`$\begin{pmatrix} a & b \end{pmatrix}$`,
    raw`see \ref{smith2020} and \mystery{x}{y}`,
    raw`On Inversion in Z_{2^n-1} and K_{2,5}`,
    raw`$x^{2`,
    raw`$x_{`,
    "a trailing \\",
  );
  // The known parts around it are still converted.
  check([[raw`\emph{near} $\F_2$ and $\alpha$`, raw`near $\F_2$ and α`]]);
});

test("dollar amounts are not formulas", () => {
  same("costs $5 and $10 per month", "from $5-$10", "a $100 budget", "US$ and A$ prices");
  check([[raw`a $100 budget with $k$ arms`, "a $100 budget with k arms"]]);
});

test("braces around words go, braces that mean something stay", () => {
  check([["the {UAV}-Enabled {L}agrange {IoT} network", "the UAV-Enabled Lagrange IoT network"]]);
  same("the tiling {11,3}", "Constraint Rewriting in {log}", "{0,1}-Objectives", "{unbalanced", "un}balanced");
});

test("markup stays text and damaged input is survived", () => {
  same("<img src=x onerror=alert(1)> <b>bold</b> &amp;");
  check([[raw`\emph{<script>}`, "<script>"], [raw`\unicode{x2013}\unicode{x3c}`, raw`–\unicode{x3c}`]]);
  for (const piece of ["{", "}", "$", "\\", "\\'", "\\emph{", "$x^{", "{\\it ", "\\frac", "``"]) {
    assert.equal(typeof readable(piece.repeat(3000)), "string", piece);
  }
  assert.equal(typeof readable("{\\it ".repeat(1200) + "}".repeat(1200)), "string");
});
