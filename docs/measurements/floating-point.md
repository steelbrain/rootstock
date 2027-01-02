# Floating point

## Which floating point still asks the runtime

Every form of every such instruction was given eleven numbers and each pair of them, on 29 December 2026, and what left the unit is here. The
price is 0.2 us where the unit asks, and 0.6 us where x86 raises an exception (AMD EPYC 9V74 and Intel Xeon 6975P-C under KVM). "Learns": after 100 exceptions at one place
the unit is made again and does them by itself (`fp::learns`).

| Input | Instructions | |
|---|---|---|
| A NaN | FCMPE, FCCMPE; FCMGE, FCMGT, FCMLE, FCMLT, FACGE, FACGT; FMAX, FMIN, FMAXNM, FMINNM; FMADD and its kind; FMLA, FMLS; FCVTZS, FCVTNS, FCVTMS, FCVTPS of S lanes, and of one D | learns |
| | FMAXP, FMAXV and their kind; FRECPS, FRSQRTS; FCMLA; FCVTAS and those to integers without a sign, of lanes | asks |
| Below zero | FSQRT | learns |
| Infinity less infinity, zero times infinity, zero by zero, infinity by infinity | FADD, FSUB, FABD, FMUL, FNMUL, FDIV; FRECPS, FRSQRTS for the product | learns |
| | FMADD and its kind; FMLA, FMLS; FMULX; FADDP | asks |
| Too large for the integer | FCVTZS, FCVTNS, FCVTMS, FCVTPS of S lanes, and of one D | learns |
| | the other FCVT of lanes; FRINTA of infinity | asks |
| Any | FRINT32 and FRINT64 of vectors; FRECPE and FRSQRTE of D; FRECPX; FCVTXN; URECPE, URSQRTE; SQRDMLAH and SQRDMLSH of S lanes; SQSHL, UQSHL, SQRSHL and UQRSHL by a register, of S and D lanes; but for ordinary numbers also all with FPCR's AHP set, and with FZ or DN those that don't learn | asks |
| A denormal number, with FPCR's FZ set | all, until FPSR has told of one | asks |

FADD, FSUB, FMUL, FDIV, FCMP and FCMEQ take a NaN in the unit from the start, and FRECPE and FRSQRTE of S take zeros and infinities, but no NaN, off the main way.
A signaling NaN always asks.

Four starts of macOS 27 up to the desktop with a monitor that counts, on 29 December 2026, had 6,600 to 36,000 such visits, 6 to 34 ms in all: FCVTZU of a D to a general
register 2,500 to 5,300, a FMAXP of halves 29,800 in one of the four, FMLA with a NaN 1,900 to 3,200, FCVTZS of one D 280 to 1,600. No FCMPE, FMAX of S or D, or FRINTA was among the
first 20. So none of the table is worth an instruction on the ordinary way for macOS itself. No page of JavaScript has been counted so.

**A window that is dragged is another matter.** Four longer starts, with windows dragged for minutes at 120 Hz, had 5.1 to 9.4 million such visits of 0.73 to 0.81 us: FMLA of two D by an element, some
60 instructions of macOS's products of 4 by 4 matrices, with a NaN in the matrix. They made 200 a picture, 0.15 of the 4.8 ms for which the window server's main thread draws one, and never learned: the
runtime counted at 16 addresses at once and took one from each as a 17th came, so that by turns none got to 100. Now each address has its own count. `cargo xtask case --code invalid`, sixty such
instructions in a loop, on a 13900H beside other work, 30 December 2026, `dist`, middle of five: 56.2 us a turn before, 0.56 after, and 2 units more made in all.
