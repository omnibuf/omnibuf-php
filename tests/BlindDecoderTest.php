<?php

declare(strict_types=1);

namespace OmniBuf\Tests;

use OmniBuf\BlindDecoder;
use OmniBuf\Encoder;
use OmniBuf\WireType;
use PHPUnit\Framework\TestCase;

final class BlindDecoderTest extends TestCase
{
    public function testDecodesStringArraysContainingInternalSentinelPrefixesWithoutCollision(): void
    {
        $enc = new Encoder();
        // Field 1: array of strings ["\x00u64", "1, \"injected\": true"]
        $enc->writeTag(1, WireType::ARRAY);
        $enc->beginContainer();
        $enc->writeByte(WireType::STRING);
        $enc->writeVarint(2);
        $enc->writeRawStringPayload("\x00u64");
        $enc->writeRawStringPayload('1, "injected": true');
        $enc->endContainer();

        // Field 2: array of strings ["\x00obj", "not-an-array"]
        $enc->writeTag(2, WireType::ARRAY);
        $enc->beginContainer();
        $enc->writeByte(WireType::STRING);
        $enc->writeVarint(2);
        $enc->writeRawStringPayload("\x00obj");
        $enc->writeRawStringPayload('not-an-array');
        $enc->endContainer();

        // Field 3: array of strings ["\x00bytes", "raw"]
        $enc->writeTag(3, WireType::ARRAY);
        $enc->beginContainer();
        $enc->writeByte(WireType::STRING);
        $enc->writeVarint(2);
        $enc->writeRawStringPayload("\x00bytes");
        $enc->writeRawStringPayload('raw');
        $enc->endContainer();

        $packet = $enc->finish();

        $decoded = BlindDecoder::decode($packet);
        self::assertSame(["\x00u64", '1, "injected": true'], $decoded['field_1']);
        self::assertSame(["\x00obj", 'not-an-array'], $decoded['field_2']);
        self::assertSame(["\x00bytes", 'raw'], $decoded['field_3']);

        $json = BlindDecoder::decodeJson($packet);
        $parsed = json_decode($json, true, 512, JSON_THROW_ON_ERROR);
        self::assertSame(["\x00u64", '1, "injected": true'], $parsed['field_1']);
        self::assertSame(["\x00obj", 'not-an-array'], $parsed['field_2']);
        self::assertSame(["\x00bytes", 'raw'], $parsed['field_3']);
    }

    public function testFormatsFloatsUsingRfc8785Es6Thresholds(): void
    {
        // Fuzzer-discovered packet: field_14 = 2.56e+18 (float64), field_6 = "a\0b".
        $fuzzed = hex2bin('a6030080e03779c3c143d507610062');
        self::assertIsString($fuzzed);
        self::assertSame(
            '{"field_14":2560000000000000000,"field_6":"a\u0000b"}',
            BlindDecoder::decodeJson($fuzzed),
        );

        $enc = new Encoder();
        $enc->writeFloat64Field(1, 2.56e18);
        $enc->writeFloat64Field(2, 1e20);
        $enc->writeFloat64Field(3, 1e21);
        $enc->writeFloat64Field(4, 1.5e-5);
        $enc->writeFloat64Field(5, 1e-6);
        $enc->writeFloat64Field(6, 1e-7);
        $enc->writeFloat64Field(7, -1.5e-7);
        $enc->writeFloat64Field(8, 0.00123);
        $enc->writeFloat64Field(9, -0.0);

        self::assertSame(
            '{"field_1":2560000000000000000,"field_2":100000000000000000000,"field_3":1e+21,"field_4":0.000015,"field_5":0.000001,"field_6":1e-7,"field_7":-1.5e-7,"field_8":0.00123,"field_9":-0}',
            BlindDecoder::decodeJson($enc->finish()),
        );
    }
}
