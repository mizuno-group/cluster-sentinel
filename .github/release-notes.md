# Cluster Sentinel v1.0.8

The controller now prunes history in bounded batches and retries diagnosis
and discovery on database contention. A new index speeds up evidence lookups.
Review retention and free disk space before upgrading large databases.

The JSON status report includes per-entity probe timestamps. A CPU-only
mismatch now has the correct resource diagnosis. Agent deployment uses the
group release repository.

Before using the update script, back up the controller and review active
incidents. The script resets monitoring state and pending notifications,
including when updating only agents. Allow fresh observations to arrive
and verify alert delivery after the upgrade.

## 更新方法

中央ノードで、普段Ansibleを実行するユーザーから実行してください。

```bash
cd /path/to/cluster-sentinel
git pull --ff-only
./deploy/update.sh v1.0.8 -- -K
```

下流ノードでsudoを使う指定は、playbookの`become: true`に含まれています。`-K`でsudoのパスワードを入力します。スクリプト全体には`sudo`を付けません。

Vaultを使う場合は、`-- --ask-vault-pass -K`を付けます。SSHのパスワードも必要な場合は、`-- -k -K`を付けてください。

中央と下流を別々に更新する場合は、次のように実行します。`--agents-only`の場合も、中央ノードの状態と未解決の障害を初期化するためcontrollerを再起動します。

```bash
./deploy/update.sh v1.0.8 --parent-only
./deploy/update.sh v1.0.8 --agents-only -- -K
```

スクリプトは中央ノードの`/usr/local/bin/sentinel`と`/etc/sentinel/config.toml`を使います。詳しい手順は[運用ガイド](https://github.com/mizuno-group/cluster-sentinel/blob/v1.0.8/docs/OPERATIONS.md#アップグレード)を参照してください。

## 配布ファイル

| ファイル | 対象 |
| --- | --- |
| `sentinel-x86_64-unknown-linux-musl` | x86_64 |
| `sentinel-aarch64-unknown-linux-musl` | ARM64 |

各バイナリにSHA-256の確認用ファイルを添付します。静的リンクでビルドするため、ホストのglibcのバージョンに依存しません。
