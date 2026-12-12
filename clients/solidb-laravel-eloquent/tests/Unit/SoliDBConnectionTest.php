<?php

namespace SoliDB\Laravel\Tests\Unit;

use SoliDB\Client;
use SoliDB\Laravel\Connections\SoliDBConnection;
use PHPUnit\Framework\TestCase;

class SoliDBConnectionTest extends TestCase
{
    private function connection(Client $client): SoliDBConnection
    {
        return new class($client) extends SoliDBConnection {
            public function __construct(Client $client)
            {
                $this->client = $client;
                $this->database = 'test';
            }
        };
    }

    public function testFailedBeginLeavesNoOpenTransaction(): void
    {
        $client = $this->createMock(Client::class);
        $client->method('beginTransaction')->willThrowException(new \RuntimeException('refused'));
        $connection = $this->connection($client);
        try {
            $connection->beginTransaction();
            $this->fail('Expected beginTransaction to fail');
        } catch (\RuntimeException $error) {
            $this->assertSame('refused', $error->getMessage());
        }
        $this->assertSame(0, $connection->transactionLevel());
    }

    public function testCallbackCommitsThroughClient(): void
    {
        $client = $this->createMock(Client::class);
        $client->method('beginTransaction')->willReturn('tx:2');
        $client->expects($this->once())->method('commitTransaction')->with('tx:2');
        $connection = $this->connection($client);
        $this->assertSame(42, $connection->transaction(fn () => 42));
        $this->assertSame(0, $connection->transactionLevel());
    }

    public function testNestedBeginLeavesOuterTransactionOpen(): void
    {
        $client = $this->createMock(Client::class);
        $client->expects($this->once())->method('beginTransaction')->willReturn('tx:1');
        $client->expects($this->once())->method('rollbackTransaction')->with('tx:1');
        $connection = $this->connection($client);
        $connection->beginTransaction();
        try {
            $connection->beginTransaction();
            $this->fail('A nested transaction must fail');
        } catch (\LogicException $e) {
            $this->assertStringContainsString('nested', $e->getMessage());
        }
        $connection->rollBack(1);
        $this->assertSame(1, $connection->transactionLevel());
        $connection->rollBack();
        $this->assertSame(0, $connection->transactionLevel());
    }
}
