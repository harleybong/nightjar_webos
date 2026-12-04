# Nightjar para LG webOS 4

O Nightjar para TV usa a interface do aplicativo de PC. A tela inicial, a biblioteca com capas, as páginas de jogos e PCs, as configurações e o Centro de Controle vêm do mesmo código de interface. O controle remoto, o ponteiro do Magic Remote e o gamepad navegam pelas telas.

O alvo do IPK é a **LG 65UK6500 com webOS 4.4, ARM de 32 bits e glibc 2.24**. A reprodução usa o NDL DirectMedia para H.264 até 1080p. O Starfish recebe H.264 em 4K e HEVC até 4K60. O som usa Opus estéreo nos dois modos.

## Instalar e jogar

1. Ative o Developer Mode da LG, reinicie a TV se o aplicativo pedir e ative o Key Server.
2. Adicione a TV no webOS Dev Manager e instale `com.nightjar.webos_0.4.2_arm.ipk`.
3. Abra **Nightjar** na TV. Selecione um PC descoberto na rede ou escolha **Adicionar PC**. Informe o IP ou nome do PC. Inclua a porta se o host usar uma porta diferente de 47989, como em `192.168.1.20:47985`.
4. Digite na página de pareamento do host o PIN que aparece na TV. No Sunshine, abra a seção **PIN** no painel web do PC.
5. Abra um jogo na biblioteca. Conecte o gamepad por USB ou Bluetooth à TV.

Durante o jogo, **Voltar** no controle remoto ou **Start + Back** no gamepad abre o Centro de Controle. **Desconectar** mantém o jogo aberto no PC. **Encerrar jogo** solicita o fechamento ao host.

Na primeira abertura após atualizar da versão 0.2, o app importa o perfil de qualidade, o áudio e os PCs salvos. Ligue os PCs para confirmar seus pareamentos durante a migração. A pasta de dados preferida é `/media/developer/temp/nightjar-webos`, que também recebe o arquivo `nightjar.log`.

## Rubylight e Sunshine no mesmo PC

Quando os hosts anunciam portas de streaming diferentes, a TV lista cada um separadamente, mesmo que compartilhem o mesmo IP. Se um deles não aparecer, abra **PCs → Adicionar PC** e informe `IP_DO_PC:PORTA_DE_STREAMING`, usando a porta configurada no host que deseja adicionar. Use a porta de streaming para o cadastro. O painel web do host serve para aprovar o PIN.

## HEVC, 4K e atraso de áudio

- Em **Configurações → Vídeo → Codec de vídeo**, escolha **HEVC** para usá-lo também em 1080p. **Automático** prioriza H.264 em até 1080p, e HEVC em resoluções superiores ou se o modo de 10 bits estiver ligado. A TV precisa disponibilizar o Starfish e o PC precisa anunciar o codec.
- Em **Configurações → Vídeo → Resolução**, escolha **4K (3840×2160)**. Em uma TV UHD com suporte ao Starfish, H.264 em 4K e HEVC entregam cada quadro completo diretamente ao player de vídeo. O relógio começa no primeiro quadro aceito, e o player usa o modo de vídeo sem sincronização com áudio. O painel de desempenho mostra o tempo entre o envio do quadro e o aviso de quadro pronto do Starfish quando o firmware fornece a amostra. O Centro de Controle mostra a resolução e o codec usados.
- Em **Configurações → Áudio → Atraso do áudio**, ajuste de 0 a 500 ms em passos de 10 ms e inicie uma nova transmissão. Deixe em 0 ms se o som já estiver atrasado. Nesse ajuste a fila do app começa a tocar com 40 ms de PCM, com mais margem para variações na chegada dos pacotes. Aumente o valor se o som chegar antes da imagem.

## Bitrate automático

Em 4K, os tetos são 50 Mbps em H.264 e 60 Mbps em HEVC. Nas resoluções até 1080p, o controle permite até 65 Mbps em H.264 ou 100 Mbps em HEVC. A taxa sustentada depende do PC, do firmware da TV e da rede.

O Nightjar começa com **Reduzir antes** na opção de redução de bitrate das configurações de vídeo. Em PCs que anunciam ajuste em tempo real, a política compartilhada reduz a taxa quando há pressão sustentada e volta a subir após a estabilização, até o limite configurado. O Centro de Controle mostra a taxa alvo. A política usa perda após FEC, variação de RTT, atraso estimado de fila e tempo reportado pelo Starfish ou, quando não há amostra, o tempo de entrega ao decodificador.

Quando o PC oferece a API ABR do Foundation Sunshine, o próprio host pode adaptar o encoder com a telemetria da TV. Hosts sem ajuste em tempo real usam a taxa definida no lançamento. Alterar o bitrate manualmente no Centro de Controle suspende a adaptação para a sessão atual.

## Compilar

Em Linux, instale Rust estável via rustup, Zig **0.15.2**, CMake, Python 3, curl, patch e binutils. Na raiz do repositório, execute:

```bash
protocol/build-webos.sh
```

O build confere os downloads por SHA-256, compila o Opus e verifica o alvo ARM e a glibc dos binários. O IPK sai em `protocol/target/webos/`. A mesma compilação roda no workflow **webOS build**.

```bash
cd protocol
cargo test --locked -p nightjar-webos
cargo test --locked -p nightjar-policy bitrate
```

A verificação no Linux cobre a interface SDL/OpenGL ES e a lógica de adaptação. A reprodução física de vídeo, áudio e gamepad deve ser conferida no firmware alvo com um PC transmitindo.

### Decodificador Starfish

O build compila o módulo Starfish webOS 4 da revisão do SS4S usada no Moonlight TV 1.6.36, com as alterações de vídeo do Nightjar. O primeiro build baixa o SDK webOS com cerca de 347 MB. O código do módulo é distribuído sob LGPL v3. O módulo usa as bibliotecas de mídia da TV. Os avisos e a revisão exata do código-fonte estão em [protocol/webos/native/ss4s/NOTICE](../protocol/webos/native/ss4s/NOTICE).
