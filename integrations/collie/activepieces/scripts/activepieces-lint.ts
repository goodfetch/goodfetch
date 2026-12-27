import { Piece } from "@activepieces/pieces-framework";
import {
  lintPiece,
  runActivepiecesLint,
  type ActivepiecesLintResult,
} from "../../../shared/activepieces-lint.ts";
import { goodfetchColliePiece } from "../src/index.ts";

export type {
  ActivepiecesLintResult,
  ActivepiecesLintViolation,
} from "../../../shared/activepieces-lint.ts";

export function lintActivepiecesPiece(packageDir: string): ActivepiecesLintResult {
  return lintPiece(
    packageDir,
    "Collie",
    goodfetchColliePiece instanceof Piece ? goodfetchColliePiece : undefined,
  );
}

runActivepiecesLint(import.meta.url, lintActivepiecesPiece);
