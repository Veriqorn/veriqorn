import { createCipheriv } from "node:crypto";
import { mkdir, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";

const startTime = Date.UTC(2025, 0, 1);
const attachmentCount = 64;
const attachmentBytes = 1024 * 1024;

function attachmentContents(index: number, input: Buffer): Buffer {
  // Fixed test data that does not compress like an all-zero payload.
  const nonce = Buffer.alloc(16);
  nonce.writeUInt32BE(index);
  const cipher = createCipheriv("aes-128-ctr", Buffer.alloc(16), nonce);
  return Buffer.concat([cipher.update(input), cipher.final()]);
}

async function generate(
  output: string,
  count: number,
  withAttachments: boolean,
  batch: number,
): Promise<void> {
  const dir = resolve(output);
  await mkdir(dir); // The output must be a new directory.
  const input = Buffer.alloc(withAttachments ? attachmentBytes : 0);

  for (let index = 0; index < count; index++) {
    const testNumber = index + 1;
    const ordinal = batch * count + testNumber;
    const uuid = `00000000-0000-4000-8000-${ordinal.toString(16).padStart(12, "0")}`;
    const start = startTime + batch * count * 1000 + index * 1000;
    const status = testNumber % 10 === 0 ? "failed" : "passed";
    const source = `${uuid}-attachment.bin`;
    const hasAttachment = withAttachments && index < attachmentCount;

    if (hasAttachment) {
      await writeFile(join(dir, source), attachmentContents(ordinal, input), { flag: "wx" });
    }

    const result = {
      uuid,
      name: `Synthetic checkout ${testNumber}`,
      fullName: `synthetic.checkout.${testNumber}`,
      status,
      statusDetails: status === "failed" ? { message: "Synthetic timeout after checkout confirmation" } : undefined,
      start,
      stop: start + 600,
      steps: [{
        name: "checkout",
        status,
        start,
        stop: start + 500,
        steps: [{
          name: "confirm",
          status,
          start: start + 100,
          stop: start + 450,
          attachments: hasAttachment
            ? [{ name: "synthetic evidence", source, type: "application/octet-stream" }]
            : [],
        }],
      }],
    };

    await writeFile(join(dir, `${uuid}-result.json`), JSON.stringify(result), { flag: "wx" });
  }
}

const [output, count, profile, batchArgument, ...extra] = Bun.argv.slice(2);
const batch = batchArgument === undefined ? 0 : Number(batchArgument);

if (
  !output ||
  (count !== "1000" && count !== "10000") ||
  (profile !== "plain" && profile !== "attachments") ||
  (batchArgument !== undefined && (!/^(0|[1-9][0-9]{0,5})$/.test(batchArgument) || !Number.isSafeInteger(batch))) ||
  extra.length
) {
  console.error("Usage: bun run bench/allure-fixtures.ts <new-directory> <1000|10000> <plain|attachments> [batch]");
  process.exitCode = 1;
} else {
  try {
    await generate(output, Number(count), profile === "attachments", batch);
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  }
}
