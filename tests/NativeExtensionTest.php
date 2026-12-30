<?php

declare(strict_types=1);

namespace OmniBuf\Tests;

use OmniBuf\AttributeCodec;
use OmniBuf\Attributes\OmniBufField;
use OmniBuf\Attributes\OmniBufMessage;
use OmniBuf\Encoder;
use OmniBuf\Exception\DecodeException;
use OmniBuf\Exception\EncodeException;
use OmniBuf\Generated\Omnibuf\Bench\Location as GenLocation;
use OmniBuf\Generated\Omnibuf\Bench\Neighbor as GenNeighbor;
use OmniBuf\Generated\Omnibuf\Bench\PeerUpdate as GenPeerUpdate;
use OmniBuf\Generated\Omnibuf\Conformance\TestEditions2023;
use OmniBuf\Internal\NativeMessage;
use OmniBuf\OmniBuf;
use OmniBuf\Wire;
use OmniBuf\WireType;
use PHPUnit\Framework\TestCase;

final class NativeExtensionTest extends TestCase
{
    protected function setUp(): void
    {
        if (!\function_exists('omnibuf_native_opaque_splice')) {
            $this->markTestSkipped('ext-omnibuf is not loaded');
        }
    }

    public function testModuleVersionMatchesLibraryVersion(): void
    {
        self::assertSame(OmniBuf::VERSION, phpversion('omnibuf'));
    }

    public function testOpaqueSpliceReplacesFieldAndPreservesPrefix(): void
    {
        $enc = new Encoder();
        $enc->writeUint32Field(1, 10);
        $enc->writeStringField(2, 'before');
        $raw = $enc->finish();

        $replacement = Wire::encodeTag(2, WireType::STRING) . Wire::encodeVarint(5) . 'after';
        $spliced = \omnibuf_native_opaque_splice('', $raw, [2 => $replacement]);

        $decoded = OmniBuf::decodeBlind($spliced);
        self::assertSame(['field_1' => 10, 'field_2' => 'after'], $decoded);
    }

    public function testOpaqueSpliceRejectsStringKeys(): void
    {
        $this->expectException(DecodeException::class);
        /** @phpstan-ignore argument.type */
        \omnibuf_native_opaque_splice('', '', ['not_an_int' => 'abc']);
    }

    public function testOpaqueSpliceRejectsMalformedPacket(): void
    {
        $this->expectException(DecodeException::class);
        \omnibuf_native_opaque_splice('', "\x12\x00", [1 => '']);
    }

    public function testDecodeBlindJsonDecodesValidPacket(): void
    {
        $enc = new Encoder();
        $enc->writeUint32Field(1, 42);
        $enc->writeStringField(2, 'ok');
        $json = \omnibuf_native_decode_blind_json($enc->finish());

        self::assertSame(['field_1' => 42, 'field_2' => 'ok'], json_decode($json, true, 512, JSON_THROW_ON_ERROR));
    }

    public function testDecodeBlindJsonRejectsInvalidUtf8(): void
    {
        $badUtf8 = Wire::encodeTag(1, WireType::STRING) . Wire::encodeVarint(2) . "\xFF\xFE";

        $this->expectException(DecodeException::class);
        \omnibuf_native_decode_blind_json($badUtf8);
    }

    public function testOpaqueGetSubmsgSliceRejectsSplitTruncatedSegments(): void
    {
        $seg1 = Wire::encodeTag(1, WireType::STRING) . Wire::encodeVarint(5) . 'ab';
        $seg2 = 'cde';

        $enc = new Encoder();
        $enc->writeTag(5, WireType::SUB_MSG);
        $enc->writeRawBytesPayload($seg1);
        $enc->writeTag(5, WireType::SUB_MSG);
        $enc->writeRawBytesPayload($seg2);
        $buf = $enc->finish();

        $this->expectException(DecodeException::class);
        \omnibuf_native_opaque_get_submsg_slice($buf, 0, \strlen($buf), 5);
    }

    public function testNativeDecodeRejectsTruncatedArrayCountBeforeAllocation(): void
    {
        $schemaId = \omnibuf_native_register_schema(LimitsTargetMsg::class, [
            ['number' => 1, 'prop' => 'id', 'kind' => 'uint32', 'omitEmpty' => true, 'nullable' => false],
        ]);
        // Unknown field #99: WireArray<uint32> claiming count=1000000 in 2 bytes.
        $badArray = Wire::encodeTag(99, WireType::ARRAY)
            . Wire::encodeVarint(6)
            . \chr(WireType::UINT)
            . Wire::encodeVarint(1_000_000)
            . "\x01";

        $this->expectException(DecodeException::class);
        \omnibuf_native_decode($schemaId, $badArray, 32, 10_000_000);
    }

    public function testNativeMessageMarshalArgsAndPureParity(): void
    {
        $msg = new GenPeerUpdate(
            asn: 64512,
            routerId: 'edge-rtr-fra01.core.backbone.net',
            active: true,
            uptimeSec: 1849203,
            rssiDbm: -62,
            cpuLoad: 0.42875,
            tags: ['tier1', 'ebgp', 'eu-central', 'ixp-de-cix'],
            prefixes: [167772160, 172032000, 3232235520, 2886729728, 134744072, 134743040],
            location: new GenLocation(
                region: 'eu-central-1',
                datacenter: 'FRA-Equinix-FR5',
                city: 'Frankfurt',
                rack: 42,
                latitude: 50.1109,
                longitude: 8.6821,
            ),
            neighbors: [
                new GenNeighbor(peerAsn: 3356, router: 'ae0.fra1.level3.net', latencyUs: 850, established: true),
                new GenNeighbor(peerAsn: 1299, router: 'ffm-b5-link.telia.net', latencyUs: 920, established: true),
                new GenNeighbor(peerAsn: 174, router: 'be2040.ccr41.fra03.atlas.cogentco.com', latencyUs: 1120, established: true),
                new GenNeighbor(peerAsn: 2914, router: 'ae-12.r24.frnkge08.de.bb.gin.ntt.net', latencyUs: 980, established: false),
            ],
            sequence: 9876543210,
        );

        self::assertInstanceOf(NativeMessage::class, $msg);

        $pure = Encoder::marshalMessage($msg, false, false);
        self::assertSame($pure, $msg->marshalOmnibuf());
        self::assertSame($pure, $msg->marshalOmnibuf(false));
        self::assertSame($pure, $msg->marshalOmnibuf(true));
        self::assertSame($pure, $msg->marshalOmnibuf(true, false));

        $pureSelfDesc = Encoder::marshalMessage($msg, true, true);
        self::assertSame($pureSelfDesc, $msg->marshalOmnibuf(true, true));
        $blind = OmniBuf::decodeBlind($msg->marshalOmnibuf(true, true));
        self::assertSame('Frankfurt', $blind['location']['city']);

        $this->expectException(\ArgumentCountError::class);
        /** @phpstan-ignore arguments.count */
        $msg->marshalOmnibuf(true, false, true);
    }

    public function testNativeEncodeValidatesUtf8AcrossAllStringPaths(): void
    {
        // Valid multibyte UTF-8 across lengths 1..120 bytes (SWAR, NEON 16/32, and >64B paths).
        $samples = [
            'é',
            '🌍',
            'héllo 🌍 日本語',
            \str_repeat('a', 15) . 'é',
            \str_repeat('b', 31) . '日本語',
            \str_repeat('c', 63) . '🌍',
            \str_repeat('héllo-🌍-', 15),
        ];
        foreach ($samples as $sample) {
            $msg = new GenPeerUpdate(
                routerId: $sample,
                tags: [$sample, 'ascii', $sample],
                location: new GenLocation(city: $sample),
                neighbors: [new GenNeighbor(peerAsn: 1, router: $sample)],
            );
            $wire = $msg->marshalOmnibuf();
            self::assertSame(Encoder::marshalMessage($msg), $wire);
            $decoded = GenPeerUpdate::unmarshalOmnibuf($wire);
            self::assertSame($sample, $decoded->routerId);
            self::assertSame([$sample, 'ascii', $sample], $decoded->tags);
            self::assertSame($sample, $decoded->location?->city);
            self::assertSame($sample, $decoded->neighbors[0]->router);
        }

        // Invalid UTF-8 rejected in scalar, repeated string, leaf submsg, and repeated leaf submsg.
        $invalidCases = [
            new GenPeerUpdate(routerId: "bad\xFFutf8"),
            new GenPeerUpdate(routerId: \str_repeat('x', 80) . "\xFE"),
            new GenPeerUpdate(tags: ['ok', "bad\xC3\x28"]),
            new GenPeerUpdate(location: new GenLocation(city: "\x80invalid")),
            new GenPeerUpdate(neighbors: [new GenNeighbor(peerAsn: 1, router: "bad\xFF")]),
        ];
        foreach ($invalidCases as $case) {
            try {
                $case->marshalOmnibuf();
                self::fail('Expected EncodeException for invalid UTF-8');
            } catch (EncodeException) {
                $this->addToAssertionCount(1);
            }
        }

        // Invalid UTF-8 map key and map value rejected via AttributeCodec native path.
        $badKeyMap = new NativeMapTestMsg(['ok' => 'v', "\xFF" => 'v2']);
        try {
            AttributeCodec::marshal($badKeyMap);
            self::fail('Expected EncodeException for invalid UTF-8 map key');
        } catch (EncodeException) {
            $this->addToAssertionCount(1);
        }

        $badValMap = new NativeMapTestMsg(['ok' => "bad\xFE"]);
        try {
            AttributeCodec::marshal($badValMap);
            self::fail('Expected EncodeException for invalid UTF-8 map value');
        } catch (EncodeException) {
            $this->addToAssertionCount(1);
        }
    }

    public function testNativeEncodeStackToHeapSpillAndLargeContainers(): void
    {
        $bigStr = \str_repeat('0123456789abcdef', 1280); // 20 KiB > 4 KiB stack buffer
        $neighbors = [];
        for ($i = 0; $i < 100; $i++) {
            $neighbors[] = new GenNeighbor(
                peerAsn: 65000 + $i,
                router: 'router-' . $i . '.backbone.example.net',
                latencyUs: 100 + $i,
                established: ($i % 2) === 0,
            );
        }
        $prefixes = [];
        for ($i = 0; $i < 600; $i++) {
            $prefixes[] = ($i % 2 === 0) ? (100 + $i) : (3_000_000_000 + $i);
        }

        $msg = new GenPeerUpdate(
            asn: 64512,
            routerId: $bigStr,
            tags: \array_fill(0, 80, \str_repeat('t', 90)),
            prefixes: $prefixes,
            location: new GenLocation(region: 'us-west-2', datacenter: \str_repeat('d', 5000), latitude: 37.7749, longitude: -122.4194),
            neighbors: $neighbors,
            sequence: 42,
        );

        $wire = $msg->marshalOmnibuf();
        self::assertGreaterThan(25_000, \strlen($wire));
        self::assertSame(Encoder::marshalMessage($msg), $wire);

        $decoded = GenPeerUpdate::unmarshalOmnibuf($wire);
        self::assertSame($bigStr, $decoded->routerId);
        self::assertCount(100, $decoded->neighbors);
        self::assertSame($prefixes, $decoded->prefixes);
        self::assertSame(\str_repeat('d', 5000), $decoded->location?->datacenter);
    }

    public function testNativeMessageFallbackForOneofSchemas(): void
    {
        $msg = new TestEditions2023(
            explicitInt: 42,
            choiceInt: 99,
        );
        self::assertInstanceOf(NativeMessage::class, $msg);

        // First call discovers nativeSchemaId() === null and caches unsupported; second call hits cache.
        $wire1 = $msg->marshalOmnibuf(true);
        $wire2 = $msg->marshalOmnibuf(true);
        self::assertSame(Encoder::marshalMessage($msg, true), $wire1);
        self::assertSame($wire1, $wire2);

        $decoded = TestEditions2023::unmarshalOmnibuf($wire1);
        self::assertSame(42, $decoded->explicitInt);
        self::assertSame(99, $decoded->choiceInt);
    }
}

#[OmniBufMessage('NativeMapTestMsg')]
final class NativeMapTestMsg
{
    /** @param array<string, string> $labels */
    public function __construct(
        #[OmniBufField(1, wire: 'map', keyWire: 'string', valueWire: 'string')]
        public array $labels = [],
    ) {}
}
