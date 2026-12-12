<?php

namespace SoliDB\Laravel\Connections;

use Illuminate\Database\Connection;
use SoliDB\Client as SoliDBClient;
use SoliDB\Laravel\Query\Builders\SoliDBBuilder;
use SoliDB\Laravel\Schema\Builders\SoliDBSchemaBuilder;

class SoliDBConnection extends Connection
{
    protected ?SoliDBClient $client = null;

    protected ?string $transactionId = null;

    public function __construct(array $config)
    {
        $this->config = $config;
        $this->database = $config['database'] ?? 'default';
        $this->tablePrefix = $config['prefix'] ?? '';
        $this->client = $this->createClient($config);

        $this->useDefaultQueryGrammar();
        $this->useDefaultPostProcessor();
    }

    protected function createClient(array $config): SoliDBClient
    {
        $client = new SoliDBClient(
            $config['host'] ?? '127.0.0.1',
            $config['port'] ?? 6745
        );

        $client->connect();

        if (!empty($config['username']) && !empty($config['password'])) {
            $client->auth(
                $this->database,
                $config['username'],
                $config['password']
            );
        } elseif (!empty($config['api_key'])) {
            $client->authWithApiKey($this->database, $config['api_key']);
        }

        return $client;
    }

    public function getDriverName(): string
    {
        return 'solidb';
    }

    public function select($query, $bindings = [], $useReadPdo = true): array
    {
        $bindings = $this->formatBindings($bindings);

        $result = $this->client->query($this->database, $query, $bindings);

        return $result;
    }

    public function insert($query, $bindings = []): bool
    {
        $bindings = $this->formatBindings($bindings);
        $this->client->query($this->database, $query, $bindings);
        return true;
    }

    public function update($query, $bindings = []): int
    {
        $bindings = $this->formatBindings($bindings);
        $result = $this->client->query($this->database, $query, $bindings);
        return $result['updated'] ?? 0;
    }

    public function delete($query, $bindings = []): int
    {
        $bindings = $this->formatBindings($bindings);
        $result = $this->client->query($this->database, $query, $bindings);
        return $result['deleted'] ?? 0;
    }

    public function statement($query, $bindings = []): bool
    {
        $bindings = $this->formatBindings($bindings);
        $this->client->query($this->database, $query, $bindings);
        return true;
    }

    public function affectingStatement($query, $bindings = []): int
    {
        $bindings = $this->formatBindings($bindings);
        $result = $this->client->query($this->database, $query, $bindings);
        return $result['updated'] ?? $result['deleted'] ?? 0;
    }

    public function unprepared($query): array
    {
        return $this->select($query, []);
    }

    protected function formatBindings(array $bindings): array
    {
        $formatted = [];
        foreach ($bindings as $key => $value) {
            if (is_int($key)) {
                $formatted[$key] = $value;
            } else {
                $formatted[$key] = $value;
            }
        }
        return $formatted;
    }

    public function transactionLevel(): int
    {
        return $this->transactions;
    }

    // Laravel's default callback implementation commits directly through PDO.
    public function transaction(\Closure $callback, $attempts = 1)
    {
        for ($attempt = 1; $attempt <= $attempts; $attempt++) {
            $this->beginTransaction();
            try {
                $result = $callback($this);
            } catch (\Throwable $error) {
                $this->handleTransactionException($error, $attempt, $attempts);
                continue;
            }

            $this->commit();
            return $result;
        }
    }

    public function beginTransaction(): void
    {
        if ($this->transactions !== 0) {
            throw new \LogicException('SoliDB does not support nested transactions');
        }

        $this->transactionId = $this->client->beginTransaction($this->database);
        $this->transactions = 1;
    }

    public function commit(): void
    {
        if ($this->transactionId === null) {
            return;
        }

        try {
            $this->client->commitTransaction($this->transactionId);
        } finally {
            $this->transactionId = null;
            $this->transactions = 0;
        }
    }

    public function rollBack($toLevel = null): void
    {
        if (($toLevel ?? 0) !== 0 || $this->transactionId === null) {
            return;
        }

        try {
            $this->client->rollbackTransaction($this->transactionId);
        } finally {
            $this->transactionId = null;
            $this->transactions = 0;
        }
    }

    public function disconnect(): void
    {
        if ($this->client) {
            $this->client->close();
            $this->client = null;
        }
    }

    public function getClient(): SoliDBClient
    {
        return $this->client;
    }

    public function getSchemaBuilder()
    {
        if (is_null($this->schemaGrammar)) {
            $this->useDefaultSchemaGrammar();
        }

        return new SoliDBSchemaBuilder($this);
    }

    public function table($table, $as = null)
    {
        $query = new SoliDBBuilder(
            $this,
            $this->getQueryGrammar(),
            $this->getPostProcessor()
        );

        return $query->from($table);
    }

    public function getDatabaseName(): string
    {
        return $this->database;
    }

    public function setDatabaseName($database): self
    {
        $this->database = $database;
        $this->config['database'] = $database;
        
        if ($this->client) {
            $this->client->useDatabase($database);
        }
        
        return $this;
    }

    public function getServerVersion(): string
    {
        try {
            $latency = $this->client->ping();
            return '1.0.0';
        } catch (\Exception $e) {
            return 'unknown';
        }
    }
}
