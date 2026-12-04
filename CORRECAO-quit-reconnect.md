# Correção: fechar o jogo no PC e reconectar depois de desconectar (Nightjar 0.4.2, webOS)

Build que gerou o IPK `com.nightjar.webos_0.4.2_arm.ipk` testado na TV: `protocol/build-webos.sh`
(Zig 0.15.1 funcionou aqui; o script pede 0.15.2).

## O problema
- "Encerrar jogo" durante o stream mandava o `/cancel` para o PC numa thread solta, sem
  esperar terminar e sem avisar se falhasse. Se o PC recusasse (ou ainda estivesse
  encerrando a sessão RTSP), o jogo ficava aberto em silêncio.
- Uma reconexão logo depois podia começar enquanto o `/cancel` ainda estava no ar, e o
  pedido de voltar ao jogo disputava com o de fechar o jogo no PC.
- Fechar pela lista de PCs depois de uma desconexão fazia uma única tentativa de
  `/cancel`, sem retry — e depois de desconectar, a lista é o único jeito de fechar.

## Arquivos alterados
- `protocol/webos/src/tv/quit.rs` (novo): lógica compartilhada de fechar o jogo —
  retry 500 ms após recusa, consulta ao `serverinfo` por ~5 s quando volta 599 (jogo
  ainda rodando) e limite de 60 s com `cancel_pending_requests()`.
- `protocol/webos/src/tv/stream.rs`: `stop()` segura o stop gate durante todo o
  teardown, incluindo o `/cancel`, e reporta o resultado como `Event::Quit`.
- `protocol/webos/src/tv/hosts.rs`: `quit_app()` (lista de PCs) passa a usar a mesma
  lógica compartilhada, em vez de um único `cancel()`.
- `protocol/webos/src/tv/app.rs`: `end_stream(quit=true)` mostra "Closing the game on
  the PC…", só atualiza a lista de jogos depois que o PC confirma o fechamento e avisa
  se não conseguiu; `reconnect()` avisa quando não consegue iniciar; a ação nativa
  End/CloseGame só encerra o stream depois que o PC responde (`SessionActionDone`).
- `protocol/webos/src/tv/main.rs`: registra o módulo `quit`.
- `protocol/build-webos.sh` e `protocol/webos/native/ss4s/build-module.sh`: só o
  ambiente de build — `tar --no-same-owner -xzf`, porque neste container o `tar`
  falhava ao tentar preservar o dono dos arquivos (`Cannot change ownership`).
  Não muda o app; pode manter ou reverter sem efeito no IPK.
